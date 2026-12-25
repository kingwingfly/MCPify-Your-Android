use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::ipc::{IpcCodec, IpcMessage, UiRpcCmd};
use phone_mcp_core::pqc::{hex_decode, hex_encode, random_bytes};
use phone_mcp_core::safety::{is_hard_denied_package, pseudonymize_sender, redact_sensitive_text};
use phone_mcp_core::types::{CaptureRule, EventSource, KillSwitch, RuleAction, RuntimeMode};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::state::{BridgeConnInfo, DAEMON_VERSION, DaemonState, now_epoch_ms};
use crate::storage::{InsertOutcome, NewEvent};
use crate::sys_unix;

const PACKAGES_LIST_PATH: &str = "/data/system/packages.list";

/// Spawn the dual-mode Bridge IPC supervisor loop.
pub fn spawn_bridge_supervisor(state: DaemonState, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut backoff_ms = 1_000u64;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let res = match state.mode {
                RuntimeMode::Root => connect_root_uds(&state, &cancel).await,
                RuntimeMode::Shell => connect_shell_loopback(&state, &cancel).await,
            };

            state.set_bridge_connected(BridgeConnInfo::default());
            let _ = state.write_health_file().await;

            match res {
                Ok(()) => {
                    backoff_ms = 1_000;
                    tracing::info!("bridge IPC session ended cleanly; reconnecting");
                }
                Err(e) => {
                    tracing::warn!(error = %e, backoff_ms, "bridge IPC disconnected");
                }
            }

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                    backoff_ms = (backoff_ms * 2).min(10_000);
                }
            }
        }
    });
}

async fn connect_root_uds(state: &DaemonState, cancel: &CancellationToken) -> Result<()> {
    let pkg = &state.config.bridge_package;
    let bridge_uid = sys_unix::resolve_package_uid_from_file(PathBuf::from(PACKAGES_LIST_PATH).as_path(), pkg)?;

    let app_files = PathBuf::from(format!("/data/user/0/{pkg}/files"));
    let secret_path = app_files.join("ipc.secret");
    let sock_path = app_files.join("bridge.sock");

    let secret = random_bytes::<32>()?;
    let secret_hex = Zeroizing::new(hex_encode(secret.as_ref()));
    sys_unix::provision_bridge_secret_root(&app_files, &secret_path, &secret_hex, bridge_uid)
        .context("provision bridge ipc.secret")?;

    let stream = tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&sock_path))
        .await
        .context("UDS connect timeout")?
        .with_context(|| format!("connect to bridge UDS {}", sock_path.display()))?;

    let peer = sys_unix::verify_uds_peer(&stream, bridge_uid, pkg)?;
    tracing::info!(
        pid = peer.pid,
        uid = peer.uid,
        selinux = ?peer.selinux_ctx,
        "verified bridge UDS peer"
    );

    run_ipc_session(stream, *secret, state, cancel).await
}

async fn connect_shell_loopback(state: &DaemonState, cancel: &CancellationToken) -> Result<()> {
    let secret = load_hex_secret(&state.paths.noroot_secret_path)?;
    let addr = &state.config.noroot_bridge_addr;
    let stream = tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .context("loopback bridge TCP connect timeout")?
        .with_context(|| format!("connect to noroot bridge at {addr}"))?;
    let _ = stream.set_nodelay(true);
    run_ipc_session(stream, *secret, state, cancel).await
}

pub fn load_hex_secret(path: &std::path::Path) -> Result<Zeroizing<[u8; 32]>> {
    let raw = Zeroizing::new(
        std::fs::read_to_string(path)
            .with_context(|| format!("read secret file {}", path.display()))?,
    );
    let bytes = Zeroizing::new(hex_decode(raw.trim())?);
    if bytes.len() != 32 {
        bail!("secret file {} must decode to 32 bytes (got {})", path.display(), bytes.len());
    }
    let mut arr = Zeroizing::new([0u8; 32]);
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

/// Core encrypted Wire Protocol v1 session driver (generic for unit testing via `tokio::io::duplex`).
pub async fn run_ipc_session<S>(
    mut stream: S,
    secret: [u8; 32],
    state: &DaemonState,
    cancel: &CancellationToken,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut codec = IpcCodec::new_daemon(secret);

    // 1. Handshake: Daemon -> Hello, Bridge -> HelloAck
    codec
        .write_message(
            &mut stream,
            &IpcMessage::Hello {
                daemon_ver: DAEMON_VERSION.to_string(),
                mode: state.mode,
            },
        )
        .await
        .context("send IPC hello")?;

    let ack = tokio::time::timeout(Duration::from_secs(5), codec.read_message(&mut stream))
        .await
        .context("timeout waiting for IPC hello_ack")??;

    match ack {
        IpcMessage::HelloAck {
            app_ver,
            flavor,
            bridge_uid,
        } => {
            tracing::info!(%app_ver, %flavor, bridge_uid, "bridge IPC handshake complete");
            state.set_bridge_connected(BridgeConnInfo {
                connected: true,
                flavor: Some(flavor),
                bridge_uid: Some(bridge_uid),
                app_ver: Some(app_ver),
            });
            let _ = state.write_health_file().await;
        }
        other => bail!("expected hello_ack from bridge, got {other:?}"),
    }

    // 2. Message dispatch loop
    loop {
        let msg = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = codec.read_message(&mut stream) => res?,
        };

        if let Some(reply) = handle_bridge_message(state, msg).await {
            codec.write_message(&mut stream, &reply).await?;
        }
    }
}

pub async fn handle_bridge_message(state: &DaemonState, msg: IpcMessage) -> Option<IpcMessage> {
    match msg {
        IpcMessage::NotifPosted {
            req_id,
            key,
            package,
            app_label,
            conv_key,
            title,
            sender,
            text,
            category,
            is_group,
            posted_at_ms,
            messages,
        } => {
            // Build combined body for regex evaluation
            let body_for_match = if messages.is_empty() {
                text.clone()
            } else {
                messages
                    .iter()
                    .map(|m| m.text.as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
            };

            let matched = state.evaluate_notification(&package, &title, &body_for_match);
            if matched.action == RuleAction::Ignore {
                return Some(IpcMessage::NotifDecision {
                    req_id,
                    key,
                    action: RuleAction::Ignore,
                });
            }

            let silently_dismissed = matched.action == RuleAction::CaptureAndDismiss;
            let captured_at_ms = now_epoch_ms();
            let clean_title = redact_sensitive_text(&title);

            if !messages.is_empty() {
                for sub in messages {
                    let raw_sender = sub.sender.unwrap_or_else(|| sender.clone());
                    let stored_sender = if matched.pseudonymize {
                        pseudonymize_sender(&state.anon_key, &conv_key, &raw_sender)
                    } else {
                        redact_sensitive_text(&raw_sender)
                    };
                    let clean_text = redact_sensitive_text(&sub.text);
                    let ev = NewEvent {
                        source: EventSource::Notification,
                        package: package.clone(),
                        app_label: app_label.clone(),
                        conv_key: conv_key.clone(),
                        title: clean_title.clone(),
                        sender: stored_sender,
                        text: clean_text,
                        category: category.clone(),
                        is_group,
                        posted_at_ms: if sub.timestamp_ms > 0 {
                            sub.timestamp_ms
                        } else {
                            posted_at_ms
                        },
                        captured_at_ms,
                        silently_dismissed,
                    };
                    if let Err(e) = state.store.insert_event(ev).await {
                        tracing::error!(error = %e, "failed to store MessagingStyle sub-event");
                    }
                }
            } else {
                let stored_sender = if matched.pseudonymize {
                    pseudonymize_sender(&state.anon_key, &conv_key, &sender)
                } else {
                    redact_sensitive_text(&sender)
                };
                let ev = NewEvent {
                    source: EventSource::Notification,
                    package,
                    app_label,
                    conv_key,
                    title: clean_title,
                    sender: stored_sender,
                    text: redact_sensitive_text(&text),
                    category,
                    is_group,
                    posted_at_ms,
                    captured_at_ms,
                    silently_dismissed,
                };
                if let Err(e) = state.store.insert_event(ev).await {
                    tracing::error!(error = %e, "failed to store notification event");
                }
            }

            let _ = state.write_health_file().await;
            Some(IpcMessage::NotifDecision {
                req_id,
                key,
                action: matched.action,
            })
        }

        IpcMessage::ShareIngested {
            req_id,
            source_pkg,
            title,
            text,
            url,
            shared_at_ms,
        } => {
            if is_hard_denied_package(&source_pkg) {
                return Some(IpcMessage::ShareAck {
                    req_id,
                    ok: false,
                    event_id: None,
                });
            }
            let clean_title = redact_sensitive_text(title.as_deref().unwrap_or("Shared Note"));
            let combined = match url {
                Some(ref u) if !u.trim().is_empty() && !text.contains(u.trim()) => {
                    format!("{}\n{}", text.trim(), u.trim())
                }
                _ => text,
            };
            let clean_text = redact_sensitive_text(&combined);
            let pkg = if source_pkg.trim().is_empty() {
                "share".to_string()
            } else {
                source_pkg
            };
            let ev = NewEvent {
                source: EventSource::ShareIntent,
                package: pkg.clone(),
                app_label: "Share".to_string(),
                conv_key: format!("share:{pkg}"),
                title: clean_title,
                sender: "self".to_string(),
                text: clean_text,
                category: Some("share".to_string()),
                is_group: false,
                posted_at_ms: if shared_at_ms > 0 {
                    shared_at_ms
                } else {
                    now_epoch_ms()
                },
                captured_at_ms: now_epoch_ms(),
                silently_dismissed: false,
            };
            match state.store.insert_event(ev).await {
                Ok(InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id)) => {
                    let _ = state.write_health_file().await;
                    Some(IpcMessage::ShareAck {
                        req_id,
                        ok: true,
                        event_id: Some(id),
                    })
                }
                Err(e) => {
                    tracing::error!(error = %e, "failed to store share_ingested");
                    Some(IpcMessage::ShareAck {
                        req_id,
                        ok: false,
                        event_id: None,
                    })
                }
            }
        }

        IpcMessage::UiRpc {
            req_id,
            cmd,
            payload,
        } => Some(handle_ui_rpc(state, req_id, cmd, payload).await),

        other => {
            tracing::warn!(?other, "unexpected IPC message from bridge");
            None
        }
    }
}

#[derive(Debug, Deserialize)]
struct UpsertRulePayload {
    #[serde(default)]
    id: String,
    package: String,
    #[serde(default)]
    title_regex: Option<String>,
    #[serde(default)]
    body_regex: Option<String>,
    action: RuleAction,
    #[serde(default = "default_true")]
    pseudonymize: bool,
    #[serde(default = "default_true")]
    enabled: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct DeleteRulePayload {
    #[serde(alias = "rule_id")]
    id: String,
}

#[derive(Debug, Deserialize)]
struct SubmitNotePayload {
    #[serde(default)]
    title: String,
    text: String,
}

#[derive(Debug, Deserialize)]
struct SetKillSwitchPayload {
    #[serde(default)]
    capture_paused: Option<bool>,
    #[serde(default)]
    act_paused: Option<bool>,
    #[serde(default)]
    allow_lockscreen_vd: Option<bool>,
}

/// Strictly restricted 6-command WebView UI RPC surface: NEVER returns historical DB rows.
async fn handle_ui_rpc(
    state: &DaemonState,
    req_id: String,
    cmd: UiRpcCmd,
    payload: serde_json::Value,
) -> IpcMessage {
    let result: Result<serde_json::Value> = async {
        match cmd {
            UiRpcCmd::GetStatus => {
                let health = state.health_status().await;
                Ok(serde_json::to_value(health)?)
            }
            UiRpcCmd::SetKillSwitch => {
                let p: SetKillSwitchPayload = serde_json::from_value(payload)
                    .context("invalid set_kill_switch payload")?;
                let prev = state.kill_switch();
                let ks = KillSwitch {
                    capture_paused: p.capture_paused.unwrap_or(prev.capture_paused),
                    act_paused: p.act_paused.unwrap_or(prev.act_paused),
                    allow_lockscreen_vd: p.allow_lockscreen_vd.unwrap_or(prev.allow_lockscreen_vd),
                };
                state.set_kill_switch(ks);
                // VirtualDisplay OS flags (0x0001EDCB vs 0x0001FDCB) are immutable after creation:
                // tear down any active VD whenever act_paused is engaged OR allow_lockscreen_vd changes in either direction.
                let lockscreen_changed = prev.allow_lockscreen_vd != ks.allow_lockscreen_vd;
                if (ks.act_paused || lockscreen_changed)
                    && let Err(e) = state.destroy_vd().await
                {
                    tracing::warn!(
                        error = %e,
                        act_paused = ks.act_paused,
                        lockscreen_changed,
                        "failed to destroy VirtualDisplay on kill-switch / lockscreen policy change"
                    );
                }
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({
                    "capture_paused": ks.capture_paused,
                    "act_paused": ks.act_paused,
                    "allow_lockscreen_vd": ks.allow_lockscreen_vd,
                }))
            }
            UiRpcCmd::ListRules => {
                let rules = state.list_rules();
                Ok(serde_json::json!({ "rules": rules }))
            }
            UiRpcCmd::UpsertRule => {
                let p: UpsertRulePayload =
                    serde_json::from_value(payload).context("invalid upsert_rule payload")?;
                let saved = state.upsert_rule(CaptureRule {
                    id: p.id,
                    package: p.package,
                    title_regex: p.title_regex.filter(|s| !s.trim().is_empty()),
                    body_regex: p.body_regex.filter(|s| !s.trim().is_empty()),
                    action: p.action,
                    pseudonymize: p.pseudonymize,
                    enabled: p.enabled,
                })?;
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({
                    "rule": saved,
                    "rules": state.list_rules(),
                }))
            }
            UiRpcCmd::DeleteRule => {
                let p: DeleteRulePayload =
                    serde_json::from_value(payload).context("invalid delete_rule payload")?;
                let deleted = state.delete_rule(&p.id)?;
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({
                    "deleted": deleted,
                    "rules": state.list_rules(),
                }))
            }
            UiRpcCmd::SubmitInboxNote => {
                let p: SubmitNotePayload =
                    serde_json::from_value(payload).context("invalid submit_inbox_note payload")?;
                let trimmed = p.text.trim();
                if trimmed.is_empty() {
                    return Err(anyhow!("note text must not be empty"));
                }
                let now = now_epoch_ms();
                let ev = NewEvent {
                    source: EventSource::ManualNote,
                    package: "manual".to_string(),
                    app_label: "Local Note".to_string(),
                    conv_key: "manual:inbox".to_string(),
                    title: redact_sensitive_text(if p.title.trim().is_empty() {
                        "Quick Note"
                    } else {
                        p.title.trim()
                    }),
                    sender: "self".to_string(),
                    text: redact_sensitive_text(trimmed),
                    category: Some("note".to_string()),
                    is_group: false,
                    posted_at_ms: now,
                    captured_at_ms: now,
                    silently_dismissed: false,
                };
                let id = match state.store.insert_event(ev).await? {
                    InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
                };
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({ "event_id": id }))
            }
        }
    }
    .await;

    match result {
        Ok(data) => IpcMessage::UiRpcResp {
            req_id,
            ok: true,
            data: Some(data),
            error: None,
        },
        Err(e) => IpcMessage::UiRpcResp {
            req_id,
            ok: false,
            data: None,
            error: Some(e.to_string()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::config::{DaemonConfig, ModePaths};
    use tempfile::tempdir;

    #[tokio::test]
    async fn full_ipc_v1_session_roundtrip() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55u8; 32]),
            vec![],
        )
        .unwrap();

        let secret = [0x99u8; 32];
        let (daemon_io, mut bridge_io) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();

        let srv_state = state.clone();
        let srv_cancel = cancel.clone();
        let srv_task = tokio::spawn(async move {
            let _ = run_ipc_session(daemon_io, secret, &srv_state, &srv_cancel).await;
        });

        let mut bridge = IpcCodec::new_bridge(secret);
        let hello = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(hello, IpcMessage::Hello { .. }));
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::HelloAck {
                    app_ver: "0.1.0".into(),
                    flavor: "noroot".into(),
                    bridge_uid: 10222,
                },
            )
            .await
            .unwrap();

        // 1. Add WeChat rule via UiRpc
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u1".into(),
                    cmd: UiRpcCmd::UpsertRule,
                    payload: serde_json::json!({
                        "package": "com.tencent.mm",
                        "title_regex": "技术群",
                        "action": "capture_and_dismiss",
                        "pseudonymize": true,
                        "enabled": true
                    }),
                },
            )
            .await
            .unwrap();
        let r1 = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r1, IpcMessage::UiRpcResp { ok: true, .. }));

        // 2. Hard-denied bank rule must fail via UiRpc
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u2".into(),
                    cmd: UiRpcCmd::UpsertRule,
                    payload: serde_json::json!({
                        "package": "com.icbc",
                        "action": "capture_only"
                    }),
                },
            )
            .await
            .unwrap();
        let r2 = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r2, IpcMessage::UiRpcResp { ok: false, .. }));

        // 3. Post notification matching rule -> CaptureAndDismiss + pseudonymized + OTP redacted
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::NotifPosted {
                    req_id: "n1".into(),
                    key: "0|com.tencent.mm|1".into(),
                    package: "com.tencent.mm".into(),
                    app_label: "WeChat".into(),
                    conv_key: "com.tencent.mm:tech".into(),
                    title: "Rust 技术群".into(),
                    sender: "张三".into(),
                    text: "验证码：889900 讨论后量子方案".into(),
                    category: Some("msg".into()),
                    is_group: true,
                    posted_at_ms: 1_700_000_000_000,
                    messages: vec![],
                },
            )
            .await
            .unwrap();
        let dec = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(
            dec,
            IpcMessage::NotifDecision {
                action: RuleAction::CaptureAndDismiss,
                ..
            }
        ));

        let q = state
            .store
            .query_notifications(crate::storage::EventQuery {
                fts_query: Some("后量子".into()),
                limit: 10,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(q.items.len(), 1);
        assert!(q.items[0].sender.starts_with("User_"));

        // 4. Setting act_paused=true via UiRpc immediately tears down any active VirtualDisplay state
        state.set_vd_state(Some(crate::state::ManagedVdState {
            display_id: 3,
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd: false,
            last_used_ms: now_epoch_ms(),
            worker_gen: state.android.worker_generation(),
        }));
        assert_eq!(state.active_vd_id(), Some(3));
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u3".into(),
                    cmd: UiRpcCmd::SetKillSwitch,
                    payload: serde_json::json!({
                        "capture_paused": false,
                        "act_paused": true
                    }),
                },
            )
            .await
            .unwrap();
        let r3 = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r3, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.active_vd_id().is_none());

        // 5. Transitioning allow_lockscreen_vd false -> true while a non-lockscreen VD is active
        // MUST also tear down the VD immediately so OS flags (0x0001EDCB vs 0x0001FDCB) never desync.
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
        });
        state.set_vd_state(Some(crate::state::ManagedVdState {
            display_id: 3,
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd: false,
            last_used_ms: now_epoch_ms(),
            worker_gen: state.android.worker_generation(),
        }));
        assert_eq!(state.active_vd_id(), Some(3));
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u4".into(),
                    cmd: UiRpcCmd::SetKillSwitch,
                    payload: serde_json::json!({
                        "capture_paused": false,
                        "act_paused": false,
                        "allow_lockscreen_vd": true
                    }),
                },
            )
            .await
            .unwrap();
        let r4 = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r4, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.kill_switch().allow_lockscreen_vd);
        assert!(state.active_vd_id().is_none());

        // Omitting allow_lockscreen_vd preserves true
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u4b".into(),
                    cmd: UiRpcCmd::SetKillSwitch,
                    payload: serde_json::json!({
                        "capture_paused": true,
                        "act_paused": false
                    }),
                },
            )
            .await
            .unwrap();
        let r4b = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r4b, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.kill_switch().allow_lockscreen_vd);

        state.set_vd_state(Some(crate::state::ManagedVdState {
            display_id: 4,
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd: true,
            last_used_ms: now_epoch_ms(),
            worker_gen: state.android.worker_generation(),
        }));
        assert_eq!(state.active_vd_id(), Some(4));

        // Transitioning allow_lockscreen_vd true -> false tears down VD immediately
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "u5".into(),
                    cmd: UiRpcCmd::SetKillSwitch,
                    payload: serde_json::json!({
                        "capture_paused": false,
                        "act_paused": false,
                        "allow_lockscreen_vd": false
                    }),
                },
            )
            .await
            .unwrap();
        let r5 = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(r5, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(!state.kill_switch().allow_lockscreen_vd);
        assert!(state.active_vd_id().is_none());
        assert!(!q.items[0].text.contains("889900"));
        assert!(q.items[0].text.contains("[REDACTED_OTP]"));

        cancel.cancel();
        let _ = srv_task.await;
        state.store.shutdown();
    }
}
