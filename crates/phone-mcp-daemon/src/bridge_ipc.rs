use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use phone_mcp_core::ipc::{IpcCodec, IpcMessage, UiRpcCmd};
use phone_mcp_core::pqc::{hex_decode, hex_encode, random_bytes};
use phone_mcp_core::safety::{is_hard_denied_package, pseudonymize_sender, redact_sensitive_text};
use phone_mcp_core::types::{CaptureRule, EventSource, KillSwitch, RuleAction, RuntimeMode};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::state::{BridgeConnInfo, DAEMON_VERSION, DaemonState, VdFrameOutcome, now_epoch_ms};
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

struct BridgePushGuard<'a>(&'a DaemonState);

impl Drop for BridgePushGuard<'_> {
    fn drop(&mut self) {
        self.0.set_bridge_push_tx(None);
    }
}

/// Core encrypted Wire Protocol v1 session driver (generic for unit testing via `tokio::io::duplex`).
/// Splits `stream` into dedicated reader and writer halves with independent `IpcCodec` instances
/// so `read_message()` (`read_exact`) is NEVER cancelled by concurrent outbound `VdStateEvent` pushes.
pub async fn run_ipc_session<S>(
    stream: S,
    secret: [u8; 32],
    state: &DaemonState,
    cancel: &CancellationToken,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let mut tx_codec = IpcCodec::new_daemon(secret);
    let mut rx_codec = IpcCodec::new_daemon(secret);

    // 1. Handshake: Daemon -> Hello, Bridge -> HelloAck
    tx_codec
        .write_message(
            &mut write_half,
            &IpcMessage::Hello {
                daemon_ver: DAEMON_VERSION.to_string(),
                mode: state.mode,
            },
        )
        .await
        .context("send IPC hello")?;

    let ack = tokio::time::timeout(Duration::from_secs(5), rx_codec.read_message(&mut read_half))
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

    // Single serialized outbound channel for BOTH proactive VdStateEvent pushes AND request replies
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<IpcMessage>();
    state.set_bridge_push_tx(Some(out_tx.clone()));
    let _push_guard = BridgePushGuard(state);

    let initial_vd_ev = state.build_vd_state_event().await;
    let _ = out_tx.send(initial_vd_ev);

    let reader_tx = out_tx.clone();
    let reader_fut = async move {
        loop {
            let msg = rx_codec.read_message(&mut read_half).await?;
            if let Some(reply) = handle_bridge_message(state, msg).await
                && reader_tx.send(reply).is_err()
            {
                break;
            }
        }
        Ok::<(), anyhow::Error>(())
    };

    let writer_fut = async move {
        while let Some(msg) = out_rx.recv().await {
            tx_codec.write_message(&mut write_half, &msg).await?;
        }
        Ok::<(), anyhow::Error>(())
    };

    // Dedicated non-cancelled reader & writer tasks; only torn down on EOF/IO error or session cancel.
    tokio::select! {
        _ = cancel.cancelled() => Ok(()),
        res = reader_fut => res,
        res = writer_fut => res,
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
    #[serde(default)]
    vd_bubble_enabled: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GetVdFramePayload {
    #[serde(default)]
    display_id: Option<u32>,
    #[serde(default = "default_preview_width")]
    max_width: u32,
    #[serde(default = "default_preview_quality")]
    quality: u8,
}

fn default_preview_width() -> u32 {
    420
}
fn default_preview_quality() -> u8 {
    60
}

#[derive(Debug, Deserialize)]
struct DestroyVdPayload {
    #[serde(default)]
    display_id: Option<u32>,
    #[serde(default)]
    all: bool,
}

/// Strictly restricted WebView & Bubble/PiP UI RPC surface: NEVER returns historical DB rows.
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
                    vd_bubble_enabled: p.vd_bubble_enabled.unwrap_or(prev.vd_bubble_enabled),
                };
                state.set_kill_switch(ks);
                // VirtualDisplay OS flags (0x0001EDCB vs 0x0001FDCB) are immutable after creation:
                // tear down all active VDs whenever act_paused is engaged OR allow_lockscreen_vd changes in either direction.
                let lockscreen_changed = prev.allow_lockscreen_vd != ks.allow_lockscreen_vd;
                let mut destroyed = 0usize;
                if ks.act_paused || lockscreen_changed {
                    match state.destroy_all_vds().await {
                        Ok(n) => destroyed = n,
                        Err(e) => tracing::warn!(
                            error = %e,
                            act_paused = ks.act_paused,
                            lockscreen_changed,
                            "failed to destroy VirtualDisplays on kill-switch / lockscreen policy change"
                        ),
                    }
                }
                if destroyed == 0
                    && (prev.act_paused != ks.act_paused
                        || prev.vd_bubble_enabled != ks.vd_bubble_enabled)
                {
                    state.notify_vd_state_changed().await;
                }
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({
                    "capture_paused": ks.capture_paused,
                    "act_paused": ks.act_paused,
                    "allow_lockscreen_vd": ks.allow_lockscreen_vd,
                    "vd_bubble_enabled": ks.vd_bubble_enabled,
                }))
            }
            UiRpcCmd::GetVdFrame => {
                let p: GetVdFramePayload = if payload.is_null() {
                    GetVdFramePayload {
                        display_id: None,
                        max_width: default_preview_width(),
                        quality: default_preview_quality(),
                    }
                } else {
                    serde_json::from_value(payload).context("invalid get_vd_frame payload")?
                };
                match state
                    .capture_guarded_vd_frame(p.display_id, true, p.max_width, p.quality)
                    .await?
                {
                    VdFrameOutcome::NoActiveVd => Ok(serde_json::json!({
                        "active": false,
                        "displays": [],
                    })),
                    VdFrameOutcome::Blocked {
                        display_id,
                        name,
                        reason,
                        displays,
                    } => Ok(serde_json::json!({
                        "active": true,
                        "display_id": display_id,
                        "name": name,
                        "blocked": true,
                        "reason": reason,
                        "jpeg_base64": serde_json::Value::Null,
                        "displays": displays,
                    })),
                    VdFrameOutcome::Frame {
                        display_id,
                        name,
                        foreground_pkg,
                        jpeg_bytes,
                        width,
                        height,
                        displays,
                    } => {
                        let b64 = base64::engine::general_purpose::STANDARD.encode(&jpeg_bytes);
                        Ok(serde_json::json!({
                            "active": true,
                            "display_id": display_id,
                            "name": name,
                            "foreground_pkg": foreground_pkg,
                            "blocked": false,
                            "width": width,
                            "height": height,
                            "jpeg_base64": b64,
                            "displays": displays,
                        }))
                    }
                }
            }
            UiRpcCmd::DestroyVd => {
                let p: DestroyVdPayload = if payload.is_null() {
                    DestroyVdPayload {
                        display_id: None,
                        all: false,
                    }
                } else {
                    serde_json::from_value(payload).context("invalid destroy_vd payload")?
                };
                if p.all {
                    let count = state.destroy_all_vds().await?;
                    Ok(serde_json::json!({
                        "destroyed": count > 0,
                        "destroyed_count": count,
                        "displays": [],
                    }))
                } else {
                    let (destroyed, displays) = state.destroy_vd_by_id(p.display_id).await?;
                    Ok(serde_json::json!({
                        "destroyed": destroyed,
                        "displays": displays,
                    }))
                }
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

        // Daemon immediately pushes initial VdStateEvent right after HelloAck
        let init_vd = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(
            init_vd,
            IpcMessage::VdStateEvent {
                ref active_displays,
                vd_bubble_enabled: true,
                act_paused: false,
            } if active_displays.is_empty()
        ));

        async fn read_rpc_resp<S: AsyncRead + Unpin>(
            bridge: &mut IpcCodec,
            io: &mut S,
        ) -> (IpcMessage, Vec<IpcMessage>) {
            let mut events = Vec::new();
            loop {
                let m = bridge.read_message(io).await.unwrap();
                if matches!(m, IpcMessage::VdStateEvent { .. }) {
                    events.push(m);
                } else {
                    return (m, events);
                }
            }
        }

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

        // 4. GetVdFrame (blocked + jpeg), DestroyVd (pushes VdStateEvent), and act_paused teardown
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                display_id: 3,
                name: "default".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                last_used_ms: now_epoch_ms(),
                worker_gen: state.android.worker_generation(),
                created_seq: 0,
            })
            .unwrap();
        assert!(state.is_active_vd(3));

        // 4a. GetVdFrame returns blocked=true when Layer 1/2 blocks
        *state.test_vd_frame_hook.write().unwrap() = Some(
            crate::state::TestVdFrameBehavior::Blocked("BLOCKED_SENSITIVE_CONTEXT".into()),
        );
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "f1".into(),
                    cmd: UiRpcCmd::GetVdFrame,
                    payload: serde_json::json!({ "display_id": 3, "max_width": 320, "quality": 60 }),
                },
            )
            .await
            .unwrap();
        let (rf1, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match rf1 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["active"], true);
                assert_eq!(d["blocked"], true);
                assert!(d["jpeg_base64"].is_null());
            }
            other => panic!("unexpected get_vd_frame blocked resp: {other:?}"),
        }

        // 4b. GetVdFrame returns base64 JPEG when clear
        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            320,
            640,
            image::Rgba([20, 40, 80, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
        *state.test_vd_frame_hook.write().unwrap() = Some(crate::state::TestVdFrameBehavior::Png {
            foreground_pkg: "com.android.settings".into(),
            png_bytes,
        });
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "f2".into(),
                    cmd: UiRpcCmd::GetVdFrame,
                    payload: serde_json::json!({ "display_id": 3, "max_width": 240, "quality": 60 }),
                },
            )
            .await
            .unwrap();
        let (rf2, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match rf2 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["active"], true);
                assert_eq!(d["blocked"], false);
                assert_eq!(d["foreground_pkg"], "com.android.settings");
                assert!(d["jpeg_base64"].as_str().is_some_and(|s| s.len() > 20));
            }
            other => panic!("unexpected get_vd_frame ok resp: {other:?}"),
        }
        *state.test_vd_frame_hook.write().unwrap() = None;

        // 4c. DestroyVd removes VD and pushes VdStateEvent
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "d1".into(),
                    cmd: UiRpcCmd::DestroyVd,
                    payload: serde_json::json!({ "display_id": 3 }),
                },
            )
            .await
            .unwrap();
        let (rd1, evs_d1) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(rd1, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.active_vd_ids().is_empty());
        let mut saw_vd_ev = !evs_d1.is_empty();
        if !saw_vd_ev {
            let ev = bridge.read_message(&mut bridge_io).await.unwrap();
            assert!(matches!(ev, IpcMessage::VdStateEvent { active_displays, .. } if active_displays.is_empty()));
            saw_vd_ev = true;
        }
        assert!(saw_vd_ev);

        // 4d. act_paused=true tears down active VD
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                display_id: 3,
                name: "default".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                last_used_ms: now_epoch_ms(),
                worker_gen: state.android.worker_generation(),
                created_seq: 0,
            })
            .unwrap();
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
        let (r3, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(r3, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.active_vd_ids().is_empty());

        // 5. Transitioning allow_lockscreen_vd false -> true AND true -> false both tear down VDs
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                display_id: 3,
                name: "default".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                last_used_ms: now_epoch_ms(),
                worker_gen: state.android.worker_generation(),
                created_seq: 0,
            })
            .unwrap();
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
        let (r4, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(r4, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.kill_switch().allow_lockscreen_vd);
        assert!(state.active_vd_ids().is_empty());

        // Omitting allow_lockscreen_vd and vd_bubble_enabled preserves current values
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
        let (r4b, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(r4b, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.kill_switch().allow_lockscreen_vd);
        assert!(state.kill_switch().vd_bubble_enabled);

        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                display_id: 4,
                name: "locked".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: true,
                last_used_ms: now_epoch_ms(),
                worker_gen: state.android.worker_generation(),
                created_seq: 0,
            })
            .unwrap();
        assert!(state.is_active_vd(4));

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
                        "allow_lockscreen_vd": false,
                        "vd_bubble_enabled": false
                    }),
                },
            )
            .await
            .unwrap();
        let (r5, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(r5, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(!state.kill_switch().allow_lockscreen_vd);
        assert!(!state.kill_switch().vd_bubble_enabled);
        assert!(state.active_vd_ids().is_empty());
        assert!(!q.items[0].text.contains("889900"));
        assert!(q.items[0].text.contains("[REDACTED_OTP]"));

        cancel.cancel();
        let _ = srv_task.await;
        state.store.shutdown();
    }

    #[tokio::test]
    async fn concurrent_vd_state_pushes_and_ui_rpc_never_corrupt_framing() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x66u8; 32]),
            vec![],
        )
        .unwrap();

        let secret = [0xAAu8; 32];
        // Deliberately tiny duplex buffer (256 bytes) to force multi-chunk partial reads/writes
        // under concurrent VdStateEvent pushes and UiRpc bursts!
        let (daemon_io, bridge_io) = tokio::io::duplex(256);
        let cancel = CancellationToken::new();

        let srv_state = state.clone();
        let srv_cancel = cancel.clone();
        let srv_task = tokio::spawn(async move {
            run_ipc_session(daemon_io, secret, &srv_state, &srv_cancel).await
        });

        let (mut b_read, mut b_write) = tokio::io::split(bridge_io);
        let mut b_rx = IpcCodec::new_bridge(secret);
        let mut b_tx = IpcCodec::new_bridge(secret);

        let hello = b_rx.read_message(&mut b_read).await.unwrap();
        assert!(matches!(hello, IpcMessage::Hello { .. }));
        b_tx.write_message(
            &mut b_write,
            &IpcMessage::HelloAck {
                app_ver: "0.1.0".into(),
                flavor: "root".into(),
                bridge_uid: 10225,
            },
        )
        .await
        .unwrap();
        let init_ev = b_rx.read_message(&mut b_read).await.unwrap();
        assert!(matches!(init_ev, IpcMessage::VdStateEvent { .. }));

        // Concurrent pusher fires 30 VdStateEvents while bridge writes 40 UiRpc calls concurrently
        let push_state = state.clone();
        let pusher = tokio::spawn(async move {
            for _ in 0..30 {
                push_state.notify_vd_state_changed().await;
                tokio::task::yield_now().await;
            }
        });

        let total_rpcs = 40usize;
        let writer = tokio::spawn(async move {
            for i in 0..total_rpcs {
                b_tx.write_message(
                    &mut b_write,
                    &IpcMessage::UiRpc {
                        req_id: format!("stress_{i}"),
                        cmd: UiRpcCmd::GetStatus,
                        payload: serde_json::json!({}),
                    },
                )
                .await
                .unwrap();
            }
            b_write
        });

        let mut rpc_seen = 0usize;
        let mut push_seen = 0usize;
        while rpc_seen < total_rpcs {
            let m = b_rx.read_message(&mut b_read).await.unwrap();
            match m {
                IpcMessage::UiRpcResp { req_id, ok, .. } => {
                    assert!(ok, "stress rpc {req_id} failed");
                    assert_eq!(req_id, format!("stress_{rpc_seen}"));
                    rpc_seen += 1;
                }
                IpcMessage::VdStateEvent { .. } => {
                    push_seen += 1;
                }
                other => panic!("unexpected stress message: {other:?}"),
            }
        }

        pusher.await.unwrap();
        let b_write = writer.await.unwrap();
        assert_eq!(rpc_seen, total_rpcs);
        assert!(push_seen > 0, "expected interleaved VdStateEvents during RPC burst");

        cancel.cancel();
        drop(b_write);
        drop(b_read);
        let _ = srv_task.await;
        state.store.shutdown();
    }
}
