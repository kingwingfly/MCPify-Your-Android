use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::ipc::{
    GetVdFramePayload, IpcCodec, IpcMessage, SetVdHumanLockPayload, UiRpcCmd,
    VdFrameRespData, VdHumanReleasePayload, VdInputPayload,
};
use phone_mcp_core::pqc::{hex_decode, hex_encode, random_bytes};
use phone_mcp_core::safety::{is_hard_denied_package, pseudonymize_sender, redact_sensitive_text};
use phone_mcp_core::types::{
    CaptureRule, EventSource, KillSwitch, PeerRole, RuleAction, RuntimeMode, VdInputEvent,
};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::state::{
    BridgeConnInfo, DAEMON_VERSION, DaemonState, HUMAN_YIELD_DURATION_MS, VdFrameOutcome,
    now_epoch_ms,
};
use crate::storage::{InsertOutcome, NewEvent};
use crate::sys_unix;

const PACKAGES_LIST_PATH: &str = "/data/system/packages.list";

/// Spawn BOTH independent dual-mode IPC supervisors (`PeerRole::Bridge` and `PeerRole::VdHost`).
pub fn spawn_peer_supervisors(state: DaemonState, cancel: CancellationToken) {
    spawn_peer_supervisor(state.clone(), PeerRole::Bridge, cancel.clone());
    spawn_peer_supervisor(state, PeerRole::VdHost, cancel);
}

fn spawn_peer_supervisor(state: DaemonState, role: PeerRole, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut backoff_ms = 1_000u64;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let res = match state.mode {
                RuntimeMode::Root => connect_root_uds(&state, role, &cancel).await,
                RuntimeMode::Shell => connect_shell_loopback(&state, role, &cancel).await,
            };

            state.set_peer_connected(role, BridgeConnInfo::default());
            let _ = state.write_health_file().await;

            match res {
                Ok(()) => {
                    backoff_ms = 1_000;
                    tracing::info!(peer = %role, "peer IPC session ended cleanly; reconnecting");
                }
                Err(e) => {
                    tracing::debug!(peer = %role, error = %e, backoff_ms, "peer IPC disconnected");
                }
            }

            let wake_fut = async {
                if role == PeerRole::VdHost {
                    state.vdhost_wake_notify.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            };

            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = wake_fut => {
                    backoff_ms = 1_000;
                    tracing::debug!("vdhost IPC supervisor woken immediately on VD creation");
                }
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                    backoff_ms = (backoff_ms * 2).min(10_000);
                }
            }
        }
    });
}

async fn connect_root_uds(
    state: &DaemonState,
    role: PeerRole,
    cancel: &CancellationToken,
) -> Result<()> {
    let (pkg, sock_name) = match role {
        PeerRole::Bridge => (&state.config.bridge_package, "bridge.sock"),
        PeerRole::VdHost => (&state.config.vdhost_package, "vdhost.sock"),
    };
    let peer_uid =
        sys_unix::resolve_package_uid_from_file(PathBuf::from(PACKAGES_LIST_PATH).as_path(), pkg)?;

    let app_files = PathBuf::from(format!("/data/user/0/{pkg}/files"));
    let secret_path = app_files.join("ipc.secret");
    let sock_path = app_files.join(sock_name);

    let secret = random_bytes::<32>()?;
    let secret_hex = Zeroizing::new(hex_encode(secret.as_ref()));
    sys_unix::provision_bridge_secret_root(&app_files, &secret_path, &secret_hex, peer_uid)
        .with_context(|| format!("provision {role} ipc.secret"))?;

    let stream = match tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&sock_path))
        .await
    {
        Ok(Ok(s)) => s,
        first_err if role == PeerRole::VdHost => {
            // Best-effort auto-wake headless io.local.vdhost/.VdHostService and retry once
            let _ = state.android.wake_vdhost_service().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            match tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&sock_path))
                .await
            {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(e)
                        .with_context(|| format!("connect to {role} UDS {}", sock_path.display()));
                }
                Err(_) => {
                    let _ = first_err;
                    bail!("{role} UDS connect timeout after wake");
                }
            }
        }
        Ok(Err(e)) => {
            return Err(e).with_context(|| format!("connect to {role} UDS {}", sock_path.display()));
        }
        Err(_) => bail!("{role} UDS connect timeout"),
    };

    let peer = sys_unix::verify_uds_peer(&stream, peer_uid, pkg)?;
    tracing::info!(
        peer = %role,
        pid = peer.pid,
        uid = peer.uid,
        selinux = ?peer.selinux_ctx,
        "verified UDS peer"
    );

    run_peer_ipc_session(stream, *secret, role, state, cancel).await
}

async fn connect_shell_loopback(
    state: &DaemonState,
    role: PeerRole,
    cancel: &CancellationToken,
) -> Result<()> {
    let secret = load_hex_secret(state.paths.noroot_secret_for(role))?;
    let addr = match role {
        PeerRole::Bridge => &state.config.noroot_bridge_addr,
        PeerRole::VdHost => &state.config.noroot_vdhost_addr,
    };
    let stream = match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await
    {
        Ok(Ok(s)) => s,
        first_err if role == PeerRole::VdHost => {
            let _ = state.android.wake_vdhost_service().await;
            tokio::time::sleep(Duration::from_millis(500)).await;
            match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(e)
                        .with_context(|| format!("connect to noroot {role} at {addr}"));
                }
                Err(_) => {
                    let _ = first_err;
                    bail!("loopback {role} TCP connect timeout after wake");
                }
            }
        }
        Ok(Err(e)) => {
            return Err(e).with_context(|| format!("connect to noroot {role} at {addr}"));
        }
        Err(_) => bail!("loopback {role} TCP connect timeout"),
    };
    let _ = stream.set_nodelay(true);
    run_peer_ipc_session(stream, *secret, role, state, cancel).await
}

pub fn load_hex_secret(path: &std::path::Path) -> Result<Zeroizing<[u8; 32]>> {
    let raw = Zeroizing::new(
        std::fs::read_to_string(path)
            .with_context(|| format!("read secret file {}", path.display()))?,
    );
    let bytes = Zeroizing::new(hex_decode(raw.trim())?);
    if bytes.len() != 32 {
        bail!(
            "secret file {} must decode to 32 bytes (got {})",
            path.display(),
            bytes.len()
        );
    }
    let mut arr = Zeroizing::new([0u8; 32]);
    arr.copy_from_slice(&bytes);
    Ok(arr)
}

struct PeerPushGuard<'a> {
    state: &'a DaemonState,
    role: PeerRole,
}

impl Drop for PeerPushGuard<'_> {
    fn drop(&mut self) {
        self.state.set_peer_push_tx(self.role, None);
    }
}

/// Core encrypted Wire Protocol v1 session driver for BOTH `PeerRole::Bridge` and `PeerRole::VdHost`
/// (generic for unit testing via `tokio::io::duplex`).
/// Splits `stream` into dedicated reader and writer halves with independent `IpcCodec` instances
/// so `read_message()` (`read_exact`) is NEVER cancelled by concurrent outbound `VdStateEvent` pushes.
pub async fn run_peer_ipc_session<S>(
    stream: S,
    secret: [u8; 32],
    role: PeerRole,
    state: &DaemonState,
    cancel: &CancellationToken,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut read_half, mut write_half) = tokio::io::split(stream);
    let mut tx_codec = IpcCodec::new_daemon(secret);
    let mut rx_codec = IpcCodec::new_daemon(secret);

    // 1. Handshake: Daemon -> Hello, Peer -> HelloAck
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
            tracing::info!(peer = %role, %app_ver, %flavor, peer_uid = bridge_uid, "peer IPC handshake complete");
            state.set_peer_connected(
                role,
                BridgeConnInfo {
                    connected: true,
                    flavor: Some(flavor),
                    bridge_uid: Some(bridge_uid),
                    app_ver: Some(app_ver),
                },
            );
            let _ = state.write_health_file().await;
        }
        other => bail!("expected hello_ack from {role}, got {other:?}"),
    }

    // Single serialized outbound channel for BOTH proactive VdStateEvent pushes AND request replies
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<IpcMessage>();
    state.set_peer_push_tx(role, Some(out_tx.clone()));
    let _push_guard = PeerPushGuard { state, role };

    // Immediately push initial VdStateEvent tailored to this peer (with full icons for VdHost, none for Bridge)
    state.send_vd_state_to_peer(role).await;

    let reader_tx = out_tx.clone();
    let reader_fut = async move {
        loop {
            let msg = rx_codec.read_message(&mut read_half).await?;
            if let Some(reply) = handle_peer_message(state, role, msg).await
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

pub async fn handle_peer_message(
    state: &DaemonState,
    role: PeerRole,
    msg: IpcMessage,
) -> Option<IpcMessage> {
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
            if role != PeerRole::Bridge {
                tracing::warn!(%role, "rejected NotifPosted from non-Bridge peer");
                return Some(IpcMessage::NotifDecision {
                    req_id,
                    key,
                    action: RuleAction::Ignore,
                });
            }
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
            if role != PeerRole::Bridge {
                tracing::warn!(%role, "rejected ShareIngested from non-Bridge peer");
                return Some(IpcMessage::ShareAck {
                    req_id,
                    ok: false,
                    event_id: None,
                });
            }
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
        } => {
            if !cmd.allowed_for(role) {
                tracing::warn!(peer = %role, ?cmd, "rejected forbidden UiRpcCmd for peer role");
                return Some(IpcMessage::UiRpcResp {
                    req_id,
                    ok: false,
                    data: None,
                    error: Some(format!(
                        "IPC_CMD_FORBIDDEN: cmd '{cmd:?}' is not allowed on peer role '{role}'"
                    )),
                });
            }
            Some(handle_ui_rpc(state, req_id, cmd, payload).await)
        }

        other => {
            tracing::warn!(peer = %role, ?other, "unexpected IPC message from peer");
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

fn default_preview_width() -> u32 {
    480
}
fn default_preview_quality() -> u8 {
    68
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
                    GetVdFramePayload::default()
                } else {
                    serde_json::from_value(payload).context("invalid get_vd_frame payload")?
                };
                let max_width = p.max_width.unwrap_or_else(default_preview_width).clamp(160, 720);
                let quality = p.quality.unwrap_or_else(default_preview_quality).clamp(30, 85);
                let resp = match state
                    .capture_guarded_vd_frame(
                        p.display_id,
                        true,
                        max_width,
                        quality,
                        p.if_none_match_hash.as_deref(),
                    )
                    .await?
                {
                    VdFrameOutcome::NoActiveVd => VdFrameRespData {
                        active: false,
                        display_id: None,
                        name: None,
                        foreground_pkg: None,
                        app_label: None,
                        blocked: false,
                        reason: None,
                        unchanged: false,
                        frame_hash: None,
                        jpeg_base64: None,
                        human_locked: false,
                        human_yield_remaining_ms: 0,
                        displays: Vec::new(),
                    },
                    VdFrameOutcome::Blocked {
                        display_id,
                        name,
                        app_label,
                        reason,
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    } => VdFrameRespData {
                        active: true,
                        display_id: Some(display_id),
                        name: Some(name),
                        foreground_pkg: None,
                        app_label,
                        blocked: true,
                        reason: Some(reason),
                        unchanged: false,
                        frame_hash: None,
                        jpeg_base64: None,
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    },
                    VdFrameOutcome::Unchanged {
                        display_id,
                        name,
                        foreground_pkg,
                        app_label,
                        frame_hash,
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    } => VdFrameRespData {
                        active: true,
                        display_id: Some(display_id),
                        name: Some(name),
                        foreground_pkg: Some(foreground_pkg),
                        app_label,
                        blocked: false,
                        reason: None,
                        unchanged: true,
                        frame_hash: Some(frame_hash),
                        jpeg_base64: None,
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    },
                    VdFrameOutcome::Frame {
                        display_id,
                        name,
                        foreground_pkg,
                        app_label,
                        frame_hash,
                        jpeg_base64,
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    } => VdFrameRespData {
                        active: true,
                        display_id: Some(display_id),
                        name: Some(name),
                        foreground_pkg: Some(foreground_pkg),
                        app_label,
                        blocked: false,
                        reason: None,
                        unchanged: false,
                        frame_hash,
                        jpeg_base64: Some(jpeg_base64),
                        human_locked,
                        human_yield_remaining_ms,
                        displays,
                    },
                };
                Ok(serde_json::to_value(resp)?)
            }
            UiRpcCmd::VdInput => {
                let p: VdInputPayload =
                    serde_json::from_value(payload).context("invalid vd_input payload")?;
                if p.display_id == 0 {
                    bail!("INVALID_DISPLAY_ID: vd_input requires display_id > 0");
                }
                match &p.event {
                    VdInputEvent::Touch { x, y, .. } if !x.is_finite() || !y.is_finite() => {
                        bail!("vd_input touch coordinates must be finite");
                    }
                    VdInputEvent::Key { keycode } if *keycode <= 0 => {
                        bail!("vd_input keycode must be > 0");
                    }
                    VdInputEvent::TextPaste { text }
                        if text.is_empty() || text.len() > 8_192 =>
                    {
                        bail!("vd_input text_paste requires 1..=8192 UTF-8 bytes");
                    }
                    _ => {}
                }

                // Refresh 5s HUMAN_ACTIVE_YIELD window & invalidate this VD's SnapshotCache BEFORE injection
                let newly_yielding = state.record_human_input(p.display_id)?;

                let handled_by_test = {
                    #[cfg(test)]
                    {
                        let mut guard = state
                            .test_vd_input_log
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        if let Some(ref mut log) = *guard {
                            let tag = match &p.event {
                                VdInputEvent::Touch { action, x, y } => {
                                    format!("touch:{action:?}:{x:.1},{y:.1}")
                                }
                                VdInputEvent::Key { keycode } => format!("key:{keycode}"),
                                VdInputEvent::TextPaste { text } => {
                                    format!("paste:len={}", text.len())
                                }
                            };
                            log.push((p.display_id, tag));
                            true
                        } else {
                            false
                        }
                    }
                    #[cfg(not(test))]
                    {
                        false
                    }
                };

                if !handled_by_test {
                    match p.event {
                        VdInputEvent::Touch { action, x, y } => {
                            state.android.inject_touch(p.display_id, action, x, y).await?;
                        }
                        VdInputEvent::Key { keycode } => {
                            state.android.inject_key(p.display_id, keycode).await?;
                        }
                        VdInputEvent::TextPaste { text } => {
                            state.android.clip_paste(&text, p.display_id).await?;
                        }
                    }
                }

                // Emit VdStateEvent ONLY on transition into human yield (avoid IPC flood on ACTION_MOVE)
                if newly_yielding {
                    state.notify_vd_state_changed().await;
                }
                Ok(serde_json::json!({
                    "ok": true,
                    "display_id": p.display_id,
                    "human_yield_remaining_ms": HUMAN_YIELD_DURATION_MS,
                }))
            }
            UiRpcCmd::SetVdHumanLock => {
                let p: SetVdHumanLockPayload = serde_json::from_value(payload)
                    .context("invalid set_vd_human_lock payload")?;
                let changed = state.set_vd_human_lock(p.display_id, p.locked)?;
                if changed {
                    let _ = state.write_health_file().await;
                    state.notify_vd_state_changed().await;
                }
                Ok(serde_json::json!({
                    "ok": true,
                    "display_id": p.display_id,
                    "human_locked": p.locked,
                }))
            }
            UiRpcCmd::VdHumanRelease => {
                let p: VdHumanReleasePayload = serde_json::from_value(payload)
                    .context("invalid vd_human_release payload")?;
                let released = state.release_human_yield(p.display_id)?;
                if released {
                    state.notify_vd_state_changed().await;
                }
                Ok(serde_json::json!({
                    "ok": true,
                    "display_id": p.display_id,
                    "released": released,
                }))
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
    use phone_mcp_core::types::VdTouchAction;
    use tempfile::tempdir;

    fn sample_vd(
        display_id: u32,
        name: &str,
        wgen: u64,
        allow_lockscreen_vd: bool,
    ) -> crate::state::ManagedVdEntry {
        crate::state::ManagedVdEntry {
            display_id,
            name: name.into(),
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd,
            foreground_pkg: None,
            app_label: None,
            icon_sha256: None,
            icon_png_b64: None,
            human_yield_until_ms: 0,
            human_locked: false,
            last_used_ms: now_epoch_ms(),
            worker_gen: wgen,
            created_seq: 0,
        }
    }

    async fn read_rpc_resp<S: AsyncRead + Unpin>(
        codec: &mut IpcCodec,
        io: &mut S,
    ) -> (IpcMessage, Vec<IpcMessage>) {
        let mut events = Vec::new();
        loop {
            let m = codec.read_message(io).await.unwrap();
            if matches!(m, IpcMessage::VdStateEvent { .. }) {
                events.push(m);
            } else {
                return (m, events);
            }
        }
    }

    #[tokio::test]
    async fn full_bridge_ipc_v1_session_roundtrip_and_allowlist() {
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
            let _ =
                run_peer_ipc_session(daemon_io, secret, PeerRole::Bridge, &srv_state, &srv_cancel)
                    .await;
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

        // Daemon immediately pushes initial VdStateEvent right after HelloAck (NEVER contains icons on Bridge)
        let init_vd = bridge.read_message(&mut bridge_io).await.unwrap();
        assert!(matches!(
            init_vd,
            IpcMessage::VdStateEvent {
                ref active_displays,
                vd_bubble_enabled: true,
                act_paused: false,
                ref icons,
            } if active_displays.is_empty() && icons.is_empty()
        ));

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

        // 2b. Bridge peer MUST fail-closed with IPC_CMD_FORBIDDEN on VdHost-only commands!
        for (idx, (cmd, payload)) in [
            (
                UiRpcCmd::GetVdFrame,
                serde_json::json!({ "display_id": 3 }),
            ),
            (
                UiRpcCmd::VdInput,
                serde_json::json!({ "display_id": 3, "event": { "kind": "key", "keycode": 4 } }),
            ),
            (
                UiRpcCmd::SetVdHumanLock,
                serde_json::json!({ "display_id": 3, "locked": true }),
            ),
            (
                UiRpcCmd::VdHumanRelease,
                serde_json::json!({ "display_id": 3 }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            bridge
                .write_message(
                    &mut bridge_io,
                    &IpcMessage::UiRpc {
                        req_id: format!("forb_{idx}"),
                        cmd,
                        payload,
                    },
                )
                .await
                .unwrap();
            let (resp, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
            match resp {
                IpcMessage::UiRpcResp {
                    ok: false,
                    error: Some(err),
                    ..
                } => assert!(
                    err.contains("IPC_CMD_FORBIDDEN"),
                    "expected IPC_CMD_FORBIDDEN for Bridge {cmd:?}, got: {err}"
                ),
                other => panic!("expected forbidden resp for Bridge {cmd:?}, got: {other:?}"),
            }
        }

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

        // 4. Bridge receives VdStateEvent WITHOUT icons even when VD carries icon_png_b64
        let wgen = state.android.worker_generation();
        let mut vd3 = sample_vd(3, "bili", wgen, false);
        vd3.foreground_pkg = Some("tv.danmaku.bili".into());
        vd3.app_label = Some("哔哩哔哩".into());
        vd3.icon_sha256 = Some("sha_bili_01".into());
        vd3.icon_png_b64 = Some("iVBORw0KGgo=".into());
        state.insert_vd_entry(vd3).unwrap();
        state.notify_vd_state_changed().await;
        let bridge_ev = bridge.read_message(&mut bridge_io).await.unwrap();
        match bridge_ev {
            IpcMessage::VdStateEvent {
                active_displays,
                icons,
                ..
            } => {
                assert_eq!(active_displays.len(), 1);
                assert_eq!(active_displays[0].app_label.as_deref(), Some("哔哩哔哩"));
                assert!(icons.is_empty(), "Bridge must NEVER receive icon PNG payloads");
            }
            other => panic!("expected VdStateEvent on Bridge, got: {other:?}"),
        }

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
        state.insert_vd_entry(sample_vd(3, "default", wgen, false)).unwrap();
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
        state.insert_vd_entry(sample_vd(3, "default", wgen, false)).unwrap();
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

        state.insert_vd_entry(sample_vd(4, "locked", wgen, true)).unwrap();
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
    async fn vdhost_peer_allowlist_icon_dedup_frame_hash_and_human_priority_control() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x56u8; 32]),
            vec![],
        )
        .unwrap();
        *state.test_vd_input_log.lock().unwrap() = Some(Vec::new());

        let wgen = state.android.worker_generation();
        let mut vd3 = sample_vd(3, "bili", wgen, false);
        vd3.foreground_pkg = Some("tv.danmaku.bili".into());
        vd3.app_label = Some("哔哩哔哩".into());
        vd3.icon_sha256 = Some("sha_bili_abc".into());
        vd3.icon_png_b64 = Some("iVBORw0KGgoBILI=".into());
        state.insert_vd_entry(vd3).unwrap();
        state.insert_vd_entry(sample_vd(4, "settings", wgen, false)).unwrap();

        let secret = [0x77u8; 32];
        let (daemon_io, mut vdhost_io) = tokio::io::duplex(64 * 1024);
        let cancel = CancellationToken::new();

        let srv_state = state.clone();
        let srv_cancel = cancel.clone();
        let srv_task = tokio::spawn(async move {
            let _ =
                run_peer_ipc_session(daemon_io, secret, PeerRole::VdHost, &srv_state, &srv_cancel)
                    .await;
        });

        let mut vh = IpcCodec::new_bridge(secret);
        let hello = vh.read_message(&mut vdhost_io).await.unwrap();
        assert!(matches!(hello, IpcMessage::Hello { .. }));
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::HelloAck {
                app_ver: "0.1.0".into(),
                flavor: "root".into(),
                bridge_uid: 10231,
            },
        )
        .await
        .unwrap();

        // 1. Initial VdStateEvent on VdHost carries icon PNG ONCE
        let init_ev = vh.read_message(&mut vdhost_io).await.unwrap();
        match init_ev {
            IpcMessage::VdStateEvent {
                active_displays,
                icons,
                ..
            } => {
                assert_eq!(active_displays.len(), 2);
                assert_eq!(icons.get("sha_bili_abc").map(String::as_str), Some("iVBORw0KGgoBILI="));
            }
            other => panic!("expected initial VdStateEvent on VdHost, got: {other:?}"),
        }
        assert!(state.health_status().await.vdhost_connected);

        // 1b. Second VdStateEvent on SAME VdHost connection deduplicates already-sent icon!
        state.notify_vd_state_changed().await;
        let second_ev = vh.read_message(&mut vdhost_io).await.unwrap();
        match second_ev {
            IpcMessage::VdStateEvent { icons, .. } => {
                assert!(icons.is_empty(), "expected icon dedup on same VdHost connection, got {icons:?}");
            }
            other => panic!("expected second VdStateEvent, got: {other:?}"),
        }

        // 2. Strict fail-closed allowlist on VdHost: rejects Bridge-only commands + NotifPosted + ShareIngested
        for (idx, (cmd, payload)) in [
            (
                UiRpcCmd::SetKillSwitch,
                serde_json::json!({ "act_paused": true }),
            ),
            (UiRpcCmd::ListRules, serde_json::json!({})),
            (
                UiRpcCmd::UpsertRule,
                serde_json::json!({ "package": "com.tencent.mm", "action": "capture_only" }),
            ),
            (
                UiRpcCmd::DeleteRule,
                serde_json::json!({ "id": "r1" }),
            ),
            (
                UiRpcCmd::SubmitInboxNote,
                serde_json::json!({ "text": "spoof" }),
            ),
        ]
        .into_iter()
        .enumerate()
        {
            vh.write_message(
                &mut vdhost_io,
                &IpcMessage::UiRpc {
                    req_id: format!("vh_forb_{idx}"),
                    cmd,
                    payload,
                },
            )
            .await
            .unwrap();
            let (resp, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
            match resp {
                IpcMessage::UiRpcResp {
                    ok: false,
                    error: Some(err),
                    ..
                } => assert!(
                    err.contains("IPC_CMD_FORBIDDEN"),
                    "expected IPC_CMD_FORBIDDEN for VdHost {cmd:?}, got: {err}"
                ),
                other => panic!("expected forbidden resp for VdHost {cmd:?}, got: {other:?}"),
            }
        }

        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::NotifPosted {
                req_id: "bad_n".into(),
                key: "k".into(),
                package: "com.tencent.mm".into(),
                app_label: "WeChat".into(),
                conv_key: "c".into(),
                title: "t".into(),
                sender: "s".into(),
                text: "body".into(),
                category: None,
                is_group: false,
                posted_at_ms: 1,
                messages: vec![],
            },
        )
        .await
        .unwrap();
        let (ndec, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(
            ndec,
            IpcMessage::NotifDecision {
                action: RuleAction::Ignore,
                ..
            }
        ));

        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::ShareIngested {
                req_id: "bad_s".into(),
                source_pkg: "com.example".into(),
                title: None,
                text: "spoof".into(),
                url: None,
                shared_at_ms: 1,
            },
        )
        .await
        .unwrap();
        let (sack, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(sack, IpcMessage::ShareAck { ok: false, .. }));

        // 3. GetVdFrame: Blocked -> Frame (with frame_hash) -> if_none_match_hash -> unchanged: true!
        *state.test_vd_frame_hook.write().unwrap() = Some(
            crate::state::TestVdFrameBehavior::Blocked("BLOCKED_SENSITIVE_CONTEXT".into()),
        );
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "f1".into(),
                cmd: UiRpcCmd::GetVdFrame,
                payload: serde_json::json!({ "display_id": 3, "max_width": 320, "quality": 65 }),
            },
        )
        .await
        .unwrap();
        let (rf1, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rf1 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["active"], true);
                assert_eq!(d["blocked"], true);
                assert!(d.get("jpeg_base64").is_none() || d["jpeg_base64"].is_null());
            }
            other => panic!("unexpected blocked get_vd_frame resp: {other:?}"),
        }

        let mut png_bytes = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            320,
            640,
            image::Rgba([20, 40, 80, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes), image::ImageFormat::Png)
        .unwrap();
        *state.test_vd_frame_hook.write().unwrap() = Some(crate::state::TestVdFrameBehavior::Png {
            foreground_pkg: "tv.danmaku.bili".into(),
            png_bytes,
            frame_hash: Some("deadbeef00112233".into()),
        });
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "f2".into(),
                cmd: UiRpcCmd::GetVdFrame,
                payload: serde_json::json!({ "display_id": 3, "max_width": 240, "quality": 65 }),
            },
        )
        .await
        .unwrap();
        let (rf2, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rf2 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["active"], true);
                assert_eq!(d["blocked"], false);
                assert_eq!(d["unchanged"], false);
                assert_eq!(d["frame_hash"], "deadbeef00112233");
                assert!(d["jpeg_base64"].as_str().is_some_and(|s| s.len() > 20));
            }
            other => panic!("unexpected ok get_vd_frame resp: {other:?}"),
        }

        // Same if_none_match_hash -> unchanged=true and jpeg_base64 omitted!
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "f3".into(),
                cmd: UiRpcCmd::GetVdFrame,
                payload: serde_json::json!({
                    "display_id": 3,
                    "max_width": 240,
                    "quality": 65,
                    "if_none_match_hash": "deadbeef00112233"
                }),
            },
        )
        .await
        .unwrap();
        let (rf3, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rf3 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["active"], true);
                assert_eq!(d["blocked"], false);
                assert_eq!(d["unchanged"], true);
                assert_eq!(d["frame_hash"], "deadbeef00112233");
                assert!(d.get("jpeg_base64").is_none() || d["jpeg_base64"].is_null());
            }
            other => panic!("unexpected unchanged get_vd_frame resp: {other:?}"),
        }
        // 3b. Navigating to a different app on VD 3 during GetVdFrame immediately refreshes
        //     label/icon and proactively pushes VdStateEvent with the new icon to VdHost!
        state.seed_icon_cache(
            "com.android.settings",
            crate::state::CachedAppIcon {
                label: "设置".into(),
                icon_sha256: "sha_settings_99".into(),
                icon_png_b64: "iVBORw0KGgoSETTINGS=".into(),
            },
        );
        let mut png_bytes2 = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            320,
            640,
            image::Rgba([80, 40, 20, 255]),
        ))
        .write_to(&mut std::io::Cursor::new(&mut png_bytes2), image::ImageFormat::Png)
        .unwrap();
        *state.test_vd_frame_hook.write().unwrap() = Some(crate::state::TestVdFrameBehavior::Png {
            foreground_pkg: "com.android.settings".into(),
            png_bytes: png_bytes2,
            frame_hash: Some("cafebabe44556677".into()),
        });
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "f4".into(),
                cmd: UiRpcCmd::GetVdFrame,
                payload: serde_json::json!({ "display_id": 3, "max_width": 240, "quality": 65 }),
            },
        )
        .await
        .unwrap();
        let (rf4, mut evs_f4) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rf4 {
            IpcMessage::UiRpcResp { ok: true, data: Some(d), .. } => {
                assert_eq!(d["foreground_pkg"], "com.android.settings");
                assert_eq!(d["app_label"], "设置");
            }
            other => panic!("unexpected app-switch get_vd_frame resp: {other:?}"),
        }
        if evs_f4.is_empty() {
            evs_f4.push(vh.read_message(&mut vdhost_io).await.unwrap());
        }
        match &evs_f4[0] {
            IpcMessage::VdStateEvent { icons, active_displays, .. } => {
                assert_eq!(
                    icons.get("sha_settings_99").map(String::as_str),
                    Some("iVBORw0KGgoSETTINGS="),
                    "expected immediate VdStateEvent with new app icon on foreground switch"
                );
                assert_eq!(active_displays[0].app_label.as_deref(), Some("设置"));
            }
            other => panic!("expected VdStateEvent on app switch, got: {other:?}"),
        }
        *state.test_vd_frame_hook.write().unwrap() = None;

        // 4. VdInput (Touch Down/Move, Key, TextPaste) + SnapshotCache invalidation + VdHumanRelease
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s_vd3".into(),
            1000,
            3,
            "tv.danmaku.bili".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s_vd4".into(),
            1000,
            4,
            "com.android.settings".into(),
            1080,
            2340,
            vec![],
        ));

        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "in1".into(),
                cmd: UiRpcCmd::VdInput,
                payload: serde_json::to_value(VdInputPayload {
                    display_id: 3,
                    event: VdInputEvent::Touch {
                        action: VdTouchAction::Down,
                        x: 120.0,
                        y: 340.5,
                    },
                })
                .unwrap(),
            },
        )
        .await
        .unwrap();
        let (rin1, mut evs_in1) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rin1, IpcMessage::UiRpcResp { ok: true, .. }));
        if evs_in1.is_empty() {
            evs_in1.push(vh.read_message(&mut vdhost_io).await.unwrap());
        }
        assert!(matches!(evs_in1[0], IpcMessage::VdStateEvent { .. }));
        // Snapshot for VD 3 cleared, sibling VD 4 preserved!
        assert!(state.snapshots.latest_for_display(3).is_none());
        assert!(state.snapshots.latest_for_display(4).is_some());
        assert!(
            state
                .check_vd_human_control(3)
                .unwrap_err()
                .to_string()
                .contains("HUMAN_ACTIVE_YIELD")
        );
        assert!(state.check_vd_human_control(4).is_ok());

        // Subsequent Touch Move must NOT emit another VdStateEvent (no IPC flood!)
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "in2".into(),
                cmd: UiRpcCmd::VdInput,
                payload: serde_json::to_value(VdInputPayload {
                    display_id: 3,
                    event: VdInputEvent::Touch {
                        action: VdTouchAction::Move,
                        x: 125.0,
                        y: 360.0,
                    },
                })
                .unwrap(),
            },
        )
        .await
        .unwrap();
        let (rin2, evs_in2) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rin2, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(evs_in2.is_empty(), "ACTION_MOVE must not flood VdStateEvent");

        // Key + TextPaste work through VdInput
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "in3".into(),
                cmd: UiRpcCmd::VdInput,
                payload: serde_json::to_value(VdInputPayload {
                    display_id: 3,
                    event: VdInputEvent::Key { keycode: 4 },
                })
                .unwrap(),
            },
        )
        .await
        .unwrap();
        let (rin3, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rin3, IpcMessage::UiRpcResp { ok: true, .. }));

        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "in4".into(),
                cmd: UiRpcCmd::VdInput,
                payload: serde_json::to_value(VdInputPayload {
                    display_id: 3,
                    event: VdInputEvent::TextPaste {
                        text: "测试中文输入".into(),
                    },
                })
                .unwrap(),
            },
        )
        .await
        .unwrap();
        let (rin4, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rin4, IpcMessage::UiRpcResp { ok: true, .. }));

        let recorded = state.test_vd_input_log.lock().unwrap().clone().unwrap();
        assert_eq!(recorded.len(), 4);
        assert_eq!(recorded[0].0, 3);
        assert!(recorded[2].1.contains("key:4"));
        assert!(recorded[3].1.contains("paste:"));

        // VdHumanRelease immediately clears yield window
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "rel1".into(),
                cmd: UiRpcCmd::VdHumanRelease,
                payload: serde_json::json!({ "display_id": 3 }),
            },
        )
        .await
        .unwrap();
        let (rrel, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rrel, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(state.check_vd_human_control(3).is_ok());

        // 5. SetVdHumanLock locks ONLY VD 3
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "lk1".into(),
                cmd: UiRpcCmd::SetVdHumanLock,
                payload: serde_json::json!({ "display_id": 3, "locked": true }),
            },
        )
        .await
        .unwrap();
        let (rlk1, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rlk1, IpcMessage::UiRpcResp { ok: true, .. }));
        assert!(
            state
                .check_vd_human_control(3)
                .unwrap_err()
                .to_string()
                .contains("VD_HUMAN_LOCKED")
        );
        assert!(state.check_vd_human_control(4).is_ok());

        // 6. Reconnect fresh VdHost session -> icon_sha256 is resent immediately on fresh connect!
        cancel.cancel();
        drop(vdhost_io);
        let _ = srv_task.await;

        let cancel2 = CancellationToken::new();
        let (daemon_io2, mut vdhost_io2) = tokio::io::duplex(64 * 1024);
        let srv_state2 = state.clone();
        let srv_cancel2 = cancel2.clone();
        let srv_task2 = tokio::spawn(async move {
            let _ = run_peer_ipc_session(
                daemon_io2,
                secret,
                PeerRole::VdHost,
                &srv_state2,
                &srv_cancel2,
            )
            .await;
        });
        let mut vh2 = IpcCodec::new_bridge(secret);
        let _ = vh2.read_message(&mut vdhost_io2).await.unwrap();
        vh2.write_message(
            &mut vdhost_io2,
            &IpcMessage::HelloAck {
                app_ver: "0.1.0".into(),
                flavor: "root".into(),
                bridge_uid: 10231,
            },
        )
        .await
        .unwrap();
        let reconn_ev = vh2.read_message(&mut vdhost_io2).await.unwrap();
        match reconn_ev {
            IpcMessage::VdStateEvent { icons, .. } => {
                assert_eq!(
                    icons.get("sha_settings_99").map(String::as_str),
                    Some("iVBORw0KGgoSETTINGS="),
                    "fresh VdHost reconnect must resend active VD icons"
                );
            }
            other => panic!("expected reconnect VdStateEvent, got: {other:?}"),
        }

        cancel2.cancel();
        let _ = srv_task2.await;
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
            run_peer_ipc_session(daemon_io, secret, PeerRole::Bridge, &srv_state, &srv_cancel)
                .await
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
