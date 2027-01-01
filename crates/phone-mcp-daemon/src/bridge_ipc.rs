use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::ipc::{
    ClearInboxPayload, DeleteEventPayload, DestroyVdPayload, IpcCodec, IpcMessage,
    ListInboxPayload, OpenDesktopPreviewPayload, RelaunchVdAppPayload, SetVdHumanLockPayload,
    UiRpcCmd, VdHumanReleasePayload, VdInputPayload,
};
use phone_mcp_core::pqc::{hex_decode, hex_encode, random_bytes};
use phone_mcp_core::safety::redact_sensitive_text;
use phone_mcp_core::types::{
    CaptureRule, EventSource, KillSwitch, PeerRole, RuleAction, RuntimeMode, VdInputEvent,
};
use regex::Regex;
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::state::{
    BridgeConnInfo, DAEMON_VERSION, DaemonState, HUMAN_YIELD_DURATION_MS, VdCloseReason,
    now_epoch_ms,
};
use crate::storage::{InsertOutcome, NewEvent};
use crate::sys_unix;

fn notif_title_unread_suffix_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Only tolerate a clipped closing bracket for the explicit over-limit
        // badge. A number or a parenthesized year can be part of the chat name.
        Regex::new(
            r"(?ix)\s*[(\[（【]\s*\d+\s*(?:[+＋]\s*)?
              (?:
                  条\s*以上\s*(?:新|未读)?消息\s*(?:…+|\.{3})?\s*[)\]）】]?
                | (?:条(?:新|未读)?(?:消息)?|个?未读|new(?:\s+messages?)?|unread(?:\s+messages?)?|messages?)
                  \s*[)\]）】]
              )\s*$",
        )
        .expect("valid notification unread suffix regex")
    })
}

/// Strip trailing unread-count badges appended by QQ / WeChat / chat apps to notification titles
/// (e.g. `"Dev 交流群(2条新消息)"`, `"Dev 交流群（3条消息）"`, `"Dev 交流群[4条]"`,
/// `"Team Chat (5 new messages)"`) while never producing an empty title.
pub fn normalize_notif_title(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let re = notif_title_unread_suffix_re();
    let mut cur = trimmed;
    while let Some(m) = re.find(cur) {
        let candidate = cur[..m.start()].trim_end();
        if candidate.is_empty() || candidate.len() == cur.len() {
            break;
        }
        cur = candidate;
    }
    cur.to_string()
}

/// Normalize `conv_key` when it embeds a raw notification title with a trailing unread badge
/// (`"{package}:{raw_title}"` -> `"{package}:{normalized_title}"`), leaving opaque IDs untouched.
pub fn normalize_notif_conv_key(
    package: &str,
    raw_title: &str,
    normalized_title: &str,
    raw_conv_key: &str,
) -> String {
    let pkg_prefix = format!("{package}:");
    if raw_conv_key == format!("{pkg_prefix}{raw_title}")
        || raw_conv_key == format!("{pkg_prefix}{}", raw_title.trim())
    {
        return format!("{pkg_prefix}{normalized_title}");
    }
    if let Some(rest) = raw_conv_key.strip_prefix(&pkg_prefix) {
        let norm_rest = normalize_notif_title(rest);
        if norm_rest != rest {
            return format!("{pkg_prefix}{norm_rest}");
        }
    }
    raw_conv_key.to_string()
}

/// Independent IPC supervisors for each peer.
pub fn spawn_peer_supervisors(state: DaemonState, cancel: CancellationToken) {
    #[cfg(target_os = "linux")]
    if state.has_manager() && state.paths.pki_dir.join("authority.json").is_file() {
        let owner = state.clone();
        let stop = cancel.clone();
        tokio::spawn(async move {
            stop.run_until_cancelled(manager_wake::watch_pairings(&owner))
                .await;
        });
    }
    if state.has_manager() {
        spawn_peer_supervisor(state.clone(), PeerRole::Bridge, cancel.clone());
    }
    spawn_peer_supervisor(state.clone(), PeerRole::Capture, cancel.clone());
    spawn_peer_supervisor(state, PeerRole::VdHost, cancel);
}

// The Manager binds a new reverse socket on every cold start. A creation
// event only shortens the retry delay. It is never evidence of peer identity.
#[cfg(target_os = "linux")]
mod manager_wake {
    use futures_util::StreamExt;
    use inotify::{EventMask, EventStream, Inotify, WatchMask};
    use std::{ffi::OsStr, io, path::Path};

    type Events = EventStream<[u8; 1024]>;

    pub(super) fn arm(files: &Path) -> io::Result<Events> {
        watch(files, WatchMask::CREATE | WatchMask::MOVED_TO)
    }

    fn watch(files: &Path, events: WatchMask) -> io::Result<Events> {
        let watcher = Inotify::init()?;
        watcher
            .watches()
            .add(files, events | WatchMask::ONLYDIR | WatchMask::DONT_FOLLOW)?;
        watcher.into_event_stream([0; 1024])
    }

    // ADB submits through a separate authority process. Arm before taking
    // the initial snapshot so a request arriving during startup cannot be lost.
    // An event, including overflow, is only a hint to re-read the owner list.
    pub(super) async fn watch_pairings(state: &super::DaemonState) {
        let dir = state.paths.pki_dir.join("pending");
        let changes = WatchMask::MOVED_TO
            | WatchMask::MOVED_FROM
            | WatchMask::DELETE
            | WatchMask::DELETE_SELF
            | WatchMask::MOVE_SELF;
        loop {
            let mut events = phone_mcp_core::pqc::create_private_dir_all(&dir)
                .ok()
                .and_then(|_| watch(&dir, changes).ok());
            loop {
                let paths = state.paths.clone();
                let Ok(Ok(pending)) =
                    tokio::task::spawn_blocking(move || crate::authority::pairing_pending(&paths))
                        .await
                else {
                    break;
                };
                state.set_pairing_pending(pending);
                let Some(stream) = events.as_mut() else { break };
                let Some(Ok(event)) = stream.next().await else {
                    break;
                };
                if event
                    .mask
                    .intersects(EventMask::IGNORED | EventMask::DELETE_SELF | EventMask::MOVE_SELF)
                {
                    break;
                }
            }
            // Re-arm a lost watch and keep a slow fallback on unsupported filesystems.
            tokio::time::sleep(super::Duration::from_secs(30)).await;
        }
    }

    pub(super) async fn wait(mut events: Events) {
        while let Some(Ok(event)) = events.next().await {
            if event.name.as_deref() == Some(OsStr::new("bridge.sock")) {
                return;
            }
        }
        // A lost watch must not cause a busy retry loop.
        std::future::pending().await
    }
}

fn peer_files(state: &DaemonState, role: PeerRole) -> PathBuf {
    PathBuf::from(format!(
        "/data/user/0/{}/files",
        state.config.peer_package(role)
    ))
}

fn spawn_peer_supervisor(state: DaemonState, role: PeerRole, cancel: CancellationToken) {
    tokio::spawn(async move {
        let mut backoff_ms = 1_000u64;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            // Arm before checking the path so even a bind during a failed
            // connection attempt is observed. Keep the timer for older ROMs.
            #[cfg(target_os = "linux")]
            let watch = if state.mode == RuntimeMode::Root && role == PeerRole::Bridge {
                manager_wake::arm(&peer_files(&state, role)).ok()
            } else {
                None
            };
            let res = match state.mode {
                RuntimeMode::Root => connect_root_uds(&state, role, &cancel).await,
                RuntimeMode::Shell => connect_shell_loopback(&state, role, &cancel).await,
            };

            // An absent Manager has no state change to write to disk.
            if role != PeerRole::Bridge || state.bridge_info().connected {
                state.set_peer_connected(role, BridgeConnInfo::default());
                let _ = state.write_health_file().await;
                if role == PeerRole::Bridge {
                    backoff_ms = 1_000;
                }
            }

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
                #[cfg(target_os = "linux")]
                if let Some(events) = watch {
                    return manager_wake::wait(events).await;
                }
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
                    tracing::debug!(peer = %role, "IPC supervisor woken");
                }
                _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {
                    // Shell mode has no access to the Manager's files. Only
                    // its local loopback client needs the shorter retry cap.
                    let cap = if role == PeerRole::Bridge && state.mode == RuntimeMode::Shell {
                        1_000
                    } else {
                        10_000
                    };
                    backoff_ms = (backoff_ms * 2).min(cap);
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
    let pkg = state.config.peer_package(role);
    let app_files = peer_files(state, role);
    let secret_path = app_files.join("ipc.secret");
    let sock_path = app_files.join(format!("{role}.sock"));
    if role != PeerRole::VdHost && !sock_path.exists() {
        bail!("{role} is not listening");
    }
    let peer_uid = crate::peer_cert::verified(&state.paths.shell_helper_dex_path, role, pkg)
        .await?
        .uid;
    // Android can freeze a cached VD Host while its listening socket still
    // accepts connections. Wake it before provisioning a fresh session so
    // old, queued handshakes can drain before the next Hello.
    if role == PeerRole::VdHost
        && let Err(e) = state.android.wake_vdhost_service().await
    {
        tracing::debug!(error = %e, "VD Host wake failed, trying authenticated socket");
    }

    let secret = random_bytes::<32>()?;
    let secret_hex = Zeroizing::new(hex_encode(secret.as_ref()));
    sys_unix::provision_bridge_secret_root(&app_files, &secret_path, &secret_hex, peer_uid)
        .with_context(|| format!("provision {role} ipc.secret"))?;

    let stream = match tokio::time::timeout(Duration::from_secs(5), UnixStream::connect(&sock_path))
        .await
    {
        Ok(Ok(s)) => s,
        _ if role == PeerRole::VdHost => {
            // A freshly started service may still be binding its socket.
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
                    bail!("{role} UDS connect timeout after wake");
                }
            }
        }
        Ok(Err(e)) => {
            return Err(e)
                .with_context(|| format!("connect to {role} UDS {}", sock_path.display()));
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
    let paired = load_hex_secret(state.paths.noroot_secret_for(role))?;
    if role == PeerRole::Bridge
        && (state.shell_manager_uid.is_none()
            || state.config.bridge_package != role.default_package()
            || state.config.noroot_bridge_addr != role.default_noroot_addr())
    {
        bail!("unprovisioned shell Manager");
    }
    // A cached Display process can be frozen after the pairing provider exits.
    // TCP still accepts connections in that state but cannot answer PMS1.
    if role == PeerRole::VdHost
        && let Err(e) = state.android.wake_vdhost_service().await
    {
        tracing::debug!(error = %e, "VD Host wake failed, trying authenticated loopback");
    }
    let addr = match role {
        PeerRole::Bridge => &state.config.noroot_bridge_addr,
        PeerRole::Capture => phone_mcp_core::config::DEFAULT_NOROOT_CAPTURE_ADDR,
        PeerRole::VdHost => &state.config.noroot_vdhost_addr,
    };
    let mut stream = match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
    {
        Ok(Ok(s)) => s,
        first_err if role == PeerRole::VdHost => {
            tokio::time::sleep(Duration::from_millis(500)).await;
            match tokio::time::timeout(Duration::from_secs(5), TcpStream::connect(addr)).await {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => {
                    return Err(e).with_context(|| format!("connect to noroot {role} at {addr}"));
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
    let secret = if role == PeerRole::Bridge {
        // Having the pairing clipboard alone must not allow an unrelated
        // loopback listener to become the owner. Fetch a second factor over
        // Binder and verify its provider before sending any encrypted data.
        let output = tokio::time::timeout(
            Duration::from_secs(4),
            shell_manager_call("prism_session").output(),
        )
        .await??;
        let raw = Zeroizing::new(output.stdout);
        if !output.status.success()
            || crate::peer_cert::shell_manager(&state.paths.shell_helper_dex_path).await?
                != state.shell_manager_uid
        {
            bail!("untrusted shell Manager");
        }
        let factor = crate::decode_noroot_secret_bytes(&crate::provider_secret(&raw)?)?;
        manager_pairing_key(&paired, &factor)
    } else {
        paired
    };
    let session_key = tokio::time::timeout(
        Duration::from_secs(5),
        shell_session_key(&mut stream, &secret, role),
    )
    .await
    .context("shell IPC preface timeout")??;
    run_peer_ipc_session(stream, *session_key, role, state, cancel).await
}

pub(super) fn shell_manager_call(method: &'static str) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new("/system/bin/content");
    cmd.args([
        "call",
        "--user",
        "0",
        "--uri",
        "content://io.local.phonebridge.shizuku",
        "--method",
        method,
    ])
    .stdin(std::process::Stdio::null())
    .stderr(std::process::Stdio::null())
    .kill_on_drop(true);
    cmd
}

fn manager_pairing_key(paired: &[u8; 32], factor: &[u8; 32]) -> Zeroizing<[u8; 32]> {
    let material = Zeroizing::new(phone_mcp_core::pqc::hmac_sha384(
        paired,
        &[b"phone-mcp/shell/manager/v1", factor],
    ));
    Zeroizing::new(material[..32].try_into().unwrap())
}

// A fresh contribution from each endpoint prevents either side from accepting a
// replayed session. Wire v1 still separates directions in the authenticated IV.
async fn shell_session_key(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &[u8; 32],
    role: PeerRole,
) -> Result<Zeroizing<[u8; 32]>> {
    let client = random_bytes::<32>()?;
    stream.write_all(b"PMS1").await?;
    stream.write_all(client.as_ref()).await?;
    stream.flush().await?;
    let mut reply = [0u8; 36];
    stream.read_exact(&mut reply).await?;
    if &reply[..4] != b"PMS1" {
        bail!("unsupported shell IPC preface");
    }
    Ok(derive_shell_key(
        secret,
        role,
        &client,
        reply[4..].try_into().unwrap(),
    ))
}

fn derive_shell_key(
    secret: &[u8; 32],
    role: PeerRole,
    client: &[u8; 32],
    server: &[u8; 32],
) -> Zeroizing<[u8; 32]> {
    let peer: &[u8] = match role {
        PeerRole::Bridge => b"bridge",
        PeerRole::Capture => b"capture",
        PeerRole::VdHost => b"vdhost",
    };
    let material = Zeroizing::new(phone_mcp_core::pqc::hmac_sha384(
        secret,
        &[b"phone-mcp/shell/PMS1/", peer, client, server],
    ));
    Zeroizing::new(material[..32].try_into().unwrap())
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

/// Shared encrypted Wire Protocol v1 session driver.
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

    let ack = tokio::time::timeout(
        Duration::from_secs(5),
        rx_codec.read_message(&mut read_half),
    )
    .await
    .context("timeout waiting for IPC hello_ack")??;

    match ack {
        IpcMessage::HelloAck {
            app_ver,
            flavor,
            bridge_uid,
        } => {
            if role == PeerRole::Bridge
                && state.mode == RuntimeMode::Shell
                && let Some(expected) = state.shell_manager_uid
                && (bridge_uid != expected || flavor != "noroot")
            {
                bail!("unexpected Manager identity");
            }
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

    // On VdHost handshake, register the live IVdSurface IBinder BEFORE sending initial VdStateEvent
    // whenever ShellHelper is already running or VDs are active (so Bubbles attach at 60 FPS immediately).
    if role == PeerRole::VdHost
        && (state.android.is_worker_running().await || !state.active_vds().is_empty())
        && let Err(e) = state.ensure_surface_host_registered().await
    {
        tracing::debug!(error = %e, "register-surface-host on VdHost handshake skipped/failed");
    }

    // Immediately push initial VdStateEvent tailored to this peer (with full icons for VdHost, none for Bridge)
    if role != PeerRole::Capture {
        state.send_vd_state_to_peer(role).await;
        if role == PeerRole::Bridge && state.has_manager() {
            state.approvals_changed();
        }
    }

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
        IpcMessage::CaptureStatus {
            listener_connected,
            battery_opt_ignored,
            queued_shares,
        } if role == PeerRole::Capture => {
            state.capture_status(listener_connected, battery_opt_ignored, queued_shares);
            let _ = state.write_health_file().await;
            None
        }
        IpcMessage::ShareQueueCleared { req_id, ok } if role == PeerRole::Capture => {
            state.queue_clear_result(&req_id, ok);
            None
        }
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
            if role != PeerRole::Capture {
                tracing::warn!(%role, "rejected NotifPosted from non-capture peer");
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

            let norm_title = normalize_notif_title(&title);
            let norm_conv_key = normalize_notif_conv_key(&package, &title, &norm_title, &conv_key);
            // Capture uses the title as a fallback when the sender is missing.
            let sender = if sender == title {
                norm_title.clone()
            } else {
                sender
            };

            let matched = state.evaluate_notification(&package, &norm_title, &body_for_match);
            if matched.action == RuleAction::Ignore {
                return Some(IpcMessage::NotifDecision {
                    req_id,
                    key,
                    action: RuleAction::Ignore,
                });
            }

            let silently_dismissed = matched.action == RuleAction::CaptureAndDismiss;
            let captured_at_ms = now_epoch_ms();
            let clean_title = redact_sensitive_text(&norm_title);

            let rolling = messages.len() > 1
                && messages
                    .iter()
                    .all(|s| s.timestamp_ms <= 0 || s.timestamp_ms == posted_at_ms);
            let mut batch = Vec::new();
            if !messages.is_empty() {
                for sub in messages {
                    let raw_sender = sub.sender.unwrap_or_else(|| sender.clone());
                    let stored_sender = redact_sensitive_text(&raw_sender);
                    let clean_text = redact_sensitive_text(&sub.text);
                    let ev = NewEvent::builder()
                        .source(EventSource::Notification)
                        .package(package.clone())
                        .app_label(app_label.clone())
                        .conv_key(norm_conv_key.clone())
                        .title(clean_title.clone())
                        .sender(stored_sender)
                        .text(clean_text)
                        .maybe_category(category.clone())
                        .is_group(is_group)
                        .posted_at_ms(if sub.timestamp_ms > 0 {
                            sub.timestamp_ms
                        } else {
                            posted_at_ms
                        })
                        .captured_at_ms(captured_at_ms)
                        .silently_dismissed(silently_dismissed)
                        .pseudonymize(matched.pseudonymize)
                        .build();
                    batch.push(ev);
                }
            } else {
                let stored_sender = redact_sensitive_text(&sender);
                let ev = NewEvent::builder()
                    .source(EventSource::Notification)
                    .package(package)
                    .app_label(app_label)
                    .conv_key(norm_conv_key)
                    .title(clean_title)
                    .sender(stored_sender)
                    .text(redact_sensitive_text(&text))
                    .maybe_category(category)
                    .is_group(is_group)
                    .posted_at_ms(posted_at_ms)
                    .captured_at_ms(captured_at_ms)
                    .silently_dismissed(silently_dismissed)
                    .pseudonymize(matched.pseudonymize)
                    .build();
                batch.push(ev);
            }
            let saved = match state.store.insert_notification(batch, rolling).await {
                Ok(n) => {
                    if n > 0 {
                        state.capture_changed();
                    }
                    true
                }
                Err(e) => {
                    tracing::error!(error=%e,"notification batch failed");
                    false
                }
            };

            let _ = state.write_health_file().await;
            Some(IpcMessage::NotifDecision {
                req_id,
                key,
                action: if saved {
                    matched.action
                } else {
                    RuleAction::Ignore
                },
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
            if role != PeerRole::Capture {
                tracing::warn!(%role, "rejected ShareIngested from non-capture peer");
                return Some(IpcMessage::ShareAck {
                    req_id,
                    ok: false,
                    event_id: None,
                });
            }
            if phone_mcp_core::safety::is_capture_denied_package(&source_pkg) {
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
            let ev = NewEvent::builder()
                .source(EventSource::ShareIntent)
                .package(pkg.clone())
                .app_label("Share".to_string())
                .conv_key(format!("share:{pkg}"))
                .title(clean_title)
                .sender("self".to_string())
                .text(clean_text)
                .category("share".to_string())
                .posted_at_ms(if shared_at_ms > 0 {
                    shared_at_ms
                } else {
                    now_epoch_ms()
                })
                .captured_at_ms(now_epoch_ms())
                .build();
            match state.store.insert_event(ev).await {
                Ok(InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id)) => {
                    let _ = state.write_health_file().await;
                    state.capture_changed();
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
            Some(handle_ui_rpc(state, role, req_id, cmd, payload).await)
        }

        _ => {
            tracing::warn!(peer = %role, "unexpected IPC message from peer");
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

/// Restricted WebView (`PeerRole::Bridge`) & Bubble/PiP (`PeerRole::VdHost`) UI RPC surface.
/// Captured inbox management (`ListInbox`/`DeleteEvent`/`ClearInbox`) is strictly restricted
/// to `PeerRole::Bridge` via `UiRpcCmd::allowed_for` (NEVER allowed on `PeerRole::VdHost`).
async fn handle_ui_rpc(
    state: &DaemonState,
    role: PeerRole,
    req_id: String,
    cmd: UiRpcCmd,
    payload: serde_json::Value,
) -> IpcMessage {
    let result: Result<serde_json::Value> = async {
        match cmd {
            UiRpcCmd::GetStatus => {
                let (health, unread) = state.health_with_unread().await;
                let mut status = serde_json::to_value(health)?;
                if role == PeerRole::Bridge {
                    let (exempt, queued) = state.capture_meta();
                    status["unread_events"] = unread.into();
                    status["owner_read"] = true.into();
                    if let (Some(start), Some(end)) = (payload["day_start_ms"].as_i64(),payload["day_end_ms"].as_i64()) {
                        status["captured_today"] = state.store.captured_today(start,end).await.ok().into();
                    }
                    status["capture_battery_exempt"] = queued.map(|_| exempt).into();
                    status["queued_shares"] = queued.into();
                    status["retention"]=state.retention_status();
                    if state.has_manager() && !state.is_identity_scoped() {
                        status["pending_operations"]=serde_json::Value::Array(state.approval_list());
                    }
                }
                Ok(status)
            }
            UiRpcCmd::SetRetention => state.set_retention(payload).await,
            UiRpcCmd::ListApprovalHistory | UiRpcCmd::ClearApprovalHistory | UiRpcCmd::ListLauncherApps | UiRpcCmd::ManageAppPolicies |
            UiRpcCmd::ManageSubscriptions | UiRpcCmd::ListAgents | UiRpcCmd::DecideOperation | UiRpcCmd::ListTemporaryGrants | UiRpcCmd::EndTemporaryConnection | UiRpcCmd::EndTemporaryGrants | UiRpcCmd::DecideAgent | UiRpcCmd::SetAgentPolicy |
            UiRpcCmd::PreviewTap | UiRpcCmd::InspectWifi | UiRpcCmd::PairAgent | UiRpcCmd::StartLan | UiRpcCmd::StopLan | UiRpcCmd::RotateServer => {
                if role != PeerRole::Bridge || !state.has_manager() || state.is_identity_scoped() {
                    bail!("IPC_CMD_FORBIDDEN: verified Manager required");
                }
                if cmd != UiRpcCmd::ListAgents && crate::gate::probe_keyguard_locked().await {
                    bail!("PHONE_LOCKED");
                }
                match cmd {
                    UiRpcCmd::InspectWifi => return crate::lan::wifi::inspect(state).await,
                    UiRpcCmd::PreviewTap => return state.preview_tap(payload).await,
                    UiRpcCmd::ManageAppPolicies => {
                        let result = crate::app_policies::manage(&state.paths, payload)?;
                        if crate::gate::probe_keyguard_locked().await {
                            bail!("PHONE_LOCKED");
                        }
                        return Ok(result);
                    }
                    UiRpcCmd::ListLauncherApps => {
                        let result = state.launcher.list(&state.paths.shell_helper_dex_path, state.mode, &payload).await
                            .map_err(|_| anyhow!("APP_LIST_UNAVAILABLE"))?;
                        if crate::gate::probe_keyguard_locked().await {
                            bail!("PHONE_LOCKED");
                        }
                        return Ok(result);
                    }
                    UiRpcCmd::ListApprovalHistory | UiRpcCmd::ClearApprovalHistory => {
                        let clear = cmd == UiRpcCmd::ClearApprovalHistory;
                        let rows = state.store.approval_history(clear).await.context("HISTORY_UNAVAILABLE")?;
                        return Ok(serde_json::json!({"entries":rows}));
                    }
                    UiRpcCmd::ManageSubscriptions => {
                        let req = crate::storage::shared::subscriptions::Request::manager(&state.paths, serde_json::from_value(payload)?)?;
                        return state.store.subscriptions(req).await;
                    }
                    UiRpcCmd::ListTemporaryGrants => return state.list_temporary_grants(),
                    UiRpcCmd::EndTemporaryConnection => {
                        let pin = payload["sha384"].as_str().context("missing fingerprint")?;
                        let handle = payload["handle"].as_str().context("missing grant")?;
                        state.end_temporary_connection(pin, handle)?;
                        return Ok(serde_json::json!({}));
                    }
                    UiRpcCmd::EndTemporaryGrants => {
                        let pin = payload["sha384"].as_str().context("missing fingerprint")?;
                        state.end_temporary_grants(pin)?;
                        return Ok(serde_json::json!({}));
                    }
                    UiRpcCmd::DecideOperation => {
                        if payload.get("help_action").is_some() {
                            state.decide_help(serde_json::from_value(payload)?).await?;
                        } else {
                            state.resolve_approval_checked(serde_json::from_value(payload)?,crate::gate::probe_keyguard_locked).await?;
                        }
                        return Ok(serde_json::json!({"operations":state.approval_list()}));
                    }
                    UiRpcCmd::SetAgentPolicy => {
                        let req = crate::storage::shared::subscriptions::Request::policy(&state.paths, payload)?;
                        state.store.subscriptions(req).await?;
                    }
                    UiRpcCmd::DecideAgent=>crate::authority::apply_local_decision(&state.paths,state.mode,serde_json::from_value(payload)?).await?,
                    UiRpcCmd::RotateServer=>{
                        let pin=payload["sha384"].as_str().context("missing fingerprint")?;
                        phone_mcp_core::pqc::parse_sha384_hex(pin)?;
                        crate::authority::local_command(&state.paths,state.mode,&["rotate-server","--sha384",pin],&[]).await?;
                    }
                    UiRpcCmd::PairAgent | UiRpcCmd::StartLan | UiRpcCmd::StopLan => {
                        let _guard = if cmd == UiRpcCmd::StopLan {
                            state.lan_changes.lock().await
                        } else {
                            state.lan_changes.try_lock().context("LAN_BUSY")?
                        };
                        if cmd == UiRpcCmd::StopLan {
                            crate::lan::wifi::stop(state);
                        } else if cmd == UiRpcCmd::PairAgent {
                            crate::pairing::start(state,payload).await?;
                        } else {
                            let addr = payload["address"].as_str().context("LAN_ADDRESS_CHANGED")?.parse()?;
                            let discover = payload["discover"].as_bool().unwrap_or(false);
                            if let Some(review) = payload.get("wifi_review") {
                                crate::lan::wifi::arm(state, addr, discover, review.as_str().context("WIFI_CHANGED")?).await?;
                            } else {
                                crate::lan::enable(state,addr,discover).await?;
                            }
                        }
                    }
                    _=>{}
                }
                let admin = state.clone();
                let ids: Vec<_> = admin.active_vds().iter().map(|vd| vd.display_id).collect();
                let foreground = crate::gate::probe_foreground_pkgs_for_displays(&ids).await;
                tokio::task::spawn_blocking(move || admin.identity_inventory(&foreground)).await?
            }
            UiRpcCmd::ClearQueuedShares => {
                state.clear_queued_shares().await?;
                Ok(serde_json::json!({"cleared": true}))
            }
            UiRpcCmd::SetKillSwitch => {
                let p: SetKillSwitchPayload = serde_json::from_value(payload)
                    .context("invalid set_kill_switch payload")?;
                let updated = state.update_kill_switch(|prev| KillSwitch {
                    capture_paused: p.capture_paused.unwrap_or(prev.capture_paused),
                    act_paused: p.act_paused.unwrap_or(prev.act_paused),
                    allow_lockscreen_vd: p.allow_lockscreen_vd.unwrap_or(prev.allow_lockscreen_vd),
                    vd_bubble_enabled: p.vd_bubble_enabled.unwrap_or(prev.vd_bubble_enabled),
                });
                let (prev, ks) = match updated {
                    Ok(pair) => pair,
                    Err(error) => {
                        if state.kill_switch().act_paused {
                            let _ = state.destroy_all_vds(true, VdCloseReason::ClosedByPause).await;
                            state.notify_vd_state_changed().await;
                        }
                        return Err(error);
                    }
                };
                // Android cannot change a live display's isolation flags.
                // A pause always wins over restoring an app on a replacement VD.
                let lockscreen_changed = prev.allow_lockscreen_vd != ks.allow_lockscreen_vd;
                let mut destroyed = 0usize;
                if ks.act_paused || lockscreen_changed {
                    let reason = if ks.act_paused || prev.act_paused {
                        VdCloseReason::ClosedByPause
                    } else {
                        VdCloseReason::LockscreenPolicyChanged
                    };
                    match state.destroy_all_vds(true, reason).await {
                        Ok(n) => destroyed = n,
                        Err(e) => tracing::warn!(
                            error = %e,
                            act_paused = ks.act_paused,
                            lockscreen_changed,
                            "failed to destroy VirtualDisplays on kill-switch / lockscreen policy change"
                        ),
                    }
                }
                if destroyed == 0 && prev.vd_bubble_enabled != ks.vd_bubble_enabled {
                    state.wake_bubble_host();
                }
                if destroyed == 0
                    && (prev.act_paused != ks.act_paused
                        || prev.vd_bubble_enabled != ks.vd_bubble_enabled
                        || lockscreen_changed)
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
            UiRpcCmd::VdResize => {
                let p = serde_json::from_value(payload).context("invalid vd_resize payload")?;
                let phone = state.clone();
                // Once dispatched the worker reply and geometry publication must
                // stay together, even if the requesting Activity disconnects.
                tokio::spawn(async move { phone.resize_bubble(p).await }).await??;
                Ok(serde_json::json!({}))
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
                        if text.is_empty() || text.chars().count() > 4_096 =>
                    {
                        bail!("vd_input text_paste requires 1..=4096 UTF-8 characters");
                    }
                    _ => {}
                }

                let expected = state.active_vd(p.display_id).context("INVALID_DISPLAY_ID")?;
                if p.layout_id != expected.input.layout_id {
                    bail!("LAYOUT_CHANGED");
                }
                let turn = state.human_turn(&expected).await?;
                // Refresh 5s HUMAN_ACTIVE_YIELD window & invalidate this VD's SnapshotCache BEFORE injection
                let newly_yielding = state.record_human_input(p.display_id)?;

                let handled_by_test = {
                    #[cfg(test)]
                    {
                        let mut guard = state.test_vd_input_log.lock();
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
                            let _ = state
                                .android
                                .input_text_unified(p.display_id, &text, false)
                                .await?;
                        }
                    }
                }

                drop(turn);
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
                let expected = state.active_vd(p.display_id).context("INVALID_DISPLAY_ID")?;
                let turn = state.human_turn(&expected).await?;
                let changed = state.set_vd_human_lock(p.display_id, p.locked)?;
                drop(turn);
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
            UiRpcCmd::OpenDesktopPreview => {
                let p: OpenDesktopPreviewPayload = if payload.is_null() {
                    OpenDesktopPreviewPayload::default()
                } else {
                    serde_json::from_value(payload)
                        .context("invalid open_desktop_preview payload")?
                };
                let (seq, focus_id) = state.request_desktop_preview(p.display_id)?;
                state.notify_vd_state_changed().await;
                Ok(serde_json::json!({
                    "ok": true,
                    "preview_open_seq": seq,
                    "display_id": focus_id,
                }))
            }
            UiRpcCmd::RelaunchVdApp => {
                let p: RelaunchVdAppPayload = serde_json::from_value(payload)
                    .context("invalid relaunch_vd_app payload")?;
                let pkg = state.relaunch_vd_app(p.display_id).await?;
                let _ = state.record_human_input(p.display_id);
                Ok(serde_json::json!({
                    "ok": true,
                    "display_id": p.display_id,
                    "package": pkg,
                }))
            }
            UiRpcCmd::DestroyVd => {
                let p: DestroyVdPayload = if payload.is_null() {
                    DestroyVdPayload::default()
                } else {
                    serde_json::from_value(payload).context("invalid destroy_vd payload")?
                };
                let close_reason = match role {
                    PeerRole::VdHost => VdCloseReason::DismissedByUser,
                    PeerRole::Bridge => VdCloseReason::ExplicitDestroy,
                    PeerRole::Capture => bail!("IPC_CMD_FORBIDDEN"),
                };
                if p.all {
                    let count = state.destroy_all_vds(p.remove_task, close_reason).await?;
                    Ok(serde_json::json!({
                        "destroyed": count > 0,
                        "destroyed_count": count,
                        "remove_task": p.remove_task,
                        "displays": [],
                    }))
                } else {
                    let (destroyed, displays) = state
                        .destroy_vd_by_id(p.display_id, p.remove_task, close_reason)
                        .await?;
                    Ok(serde_json::json!({
                        "destroyed": destroyed,
                        "remove_task": p.remove_task,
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
                let ev = NewEvent::builder()
                    .source(EventSource::ManualNote)
                    .package("manual".to_string())
                    .app_label("Local Note".to_string())
                    .conv_key("manual:inbox".to_string())
                    .title(redact_sensitive_text(if p.title.trim().is_empty() {
                        "Quick Note"
                    } else {
                        p.title.trim()
                    }))
                    .sender("self".to_string())
                    .text(redact_sensitive_text(trimmed))
                    .category("note".to_string())
                    .posted_at_ms(now)
                    .captured_at_ms(now)
                    .build();
                let id = match state.store.insert_event(ev).await? {
                    InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
                };
                let _ = state.write_health_file().await;
                Ok(serde_json::json!({ "event_id": id }))
            }
            UiRpcCmd::SetInboxRead => {
                if role != PeerRole::Bridge || state.is_identity_scoped() || crate::gate::probe_keyguard_locked().await {
                    bail!("UNLOCK_MANAGER_REQUIRED");
                }
                let unread=state.store.set_inbox_read(serde_json::from_value(payload)?).await?;
                Ok(serde_json::json!({"unread_events":unread}))
            }
            UiRpcCmd::ListInbox => {
                let p: ListInboxPayload = if payload.is_null() {
                    ListInboxPayload::default()
                } else {
                    serde_json::from_value(payload).context("invalid list_inbox payload")?
                };
                let res = state.store.list_inbox(p).await?;
                Ok(serde_json::to_value(res)?)
            }
            UiRpcCmd::DeleteEvent => {
                let p: DeleteEventPayload =
                    serde_json::from_value(payload).context("invalid delete_event payload")?;
                if p.through_id.is_some() && crate::gate::probe_keyguard_locked().await {
                    bail!("PHONE_LOCKED");
                }
                let res = state.store.delete_events(p).await?;
                let _ = state.write_health_file().await;
                Ok(serde_json::to_value(res)?)
            }
            UiRpcCmd::ClearInbox => {
                let p: ClearInboxPayload = if payload.is_null() {
                    ClearInboxPayload::default()
                } else {
                    serde_json::from_value(payload).context("invalid clear_inbox payload")?
                };
                let res = state.store.clear_inbox(p.only_consumed).await?;
                let _ = state.write_health_file().await;
                Ok(serde_json::to_value(res)?)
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn manager_bind_wakes_backoff_even_if_the_socket_was_stale() {
        use std::os::unix::net::UnixListener;
        use tokio::time::timeout;

        let dir = tempdir().unwrap();
        let socket = dir.path().join("bridge.sock");
        drop(UnixListener::bind(&socket).unwrap());
        let mut wait = std::pin::pin!(manager_wake::wait(manager_wake::arm(dir.path()).unwrap()));
        std::fs::write(dir.path().join("ipc.secret.tmp"), []).unwrap();
        assert!(timeout(Duration::from_millis(30), &mut wait).await.is_err());
        std::fs::remove_file(&socket).unwrap();
        let _manager = UnixListener::bind(&socket).unwrap();
        timeout(Duration::from_secs(1), wait).await.unwrap();
    }

    fn sample_vd(
        display_id: u32,
        name: &str,
        wgen: u64,
        allow_lockscreen_vd: bool,
    ) -> crate::state::ManagedVdEntry {
        crate::state::ManagedVdEntry {
            owner: None,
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
            input: Default::default(),
            human_yield_until_ms: 0,
            human_locked: false,
            app_exited: false,
            app_epoch: 0,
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
            (UiRpcCmd::VdResize, serde_json::json!({})),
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

        // A management UI cannot inject a notification, even for a matching rule.
        let notification = IpcMessage::NotifPosted {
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
        };
        bridge
            .write_message(&mut bridge_io, &notification)
            .await
            .unwrap();
        assert!(matches!(
            bridge.read_message(&mut bridge_io).await.unwrap(),
            IpcMessage::NotifDecision {
                action: RuleAction::Ignore,
                ..
            }
        ));
        assert!(matches!(
            handle_peer_message(&state, PeerRole::Capture, notification).await,
            Some(IpcMessage::NotifDecision {
                action: RuleAction::CaptureAndDismiss,
                ..
            })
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

        assert!(matches!(
            bridge.read_message(&mut bridge_io).await.unwrap(),
            IpcMessage::CaptureChanged {}
        ));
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
                assert!(
                    icons.is_empty(),
                    "Bridge must NEVER receive icon PNG payloads"
                );
            }
            other => panic!("expected VdStateEvent on Bridge, got: {other:?}"),
        }

        // 4b. OpenDesktopPreview from Bridge bumps preview_open_seq and broadcasts to /internal/vd/events
        let mut ev_sub = state.subscribe_vd_events();
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "odp1".into(),
                    cmd: UiRpcCmd::OpenDesktopPreview,
                    payload: serde_json::json!({ "display_id": 3 }),
                },
            )
            .await
            .unwrap();
        let (rodp, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match rodp {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["preview_open_seq"], 1);
                assert_eq!(data["display_id"], 3);
            }
            other => panic!("expected ok OpenDesktopPreview resp from Bridge, got: {other:?}"),
        }
        let pushed_json: serde_json::Value =
            serde_json::from_str(&ev_sub.recv().await.unwrap()).unwrap();
        assert_eq!(pushed_json["preview_open_seq"], 1);
        assert_eq!(pushed_json["preview_focus_display_id"], 3);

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
        assert_eq!(
            state.recent_vd_tombstone(3).unwrap().reason,
            VdCloseReason::ExplicitDestroy
        );
        let mut saw_vd_ev = !evs_d1.is_empty();
        if !saw_vd_ev {
            let ev = bridge.read_message(&mut bridge_io).await.unwrap();
            assert!(
                matches!(ev, IpcMessage::VdStateEvent { active_displays, .. } if active_displays.is_empty())
            );
            saw_vd_ev = true;
        }
        assert!(saw_vd_ev);

        // 4d. act_paused=true tears down active VD
        state
            .insert_vd_entry(sample_vd(3, "default", wgen, false))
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
        assert_eq!(
            state.recent_vd_tombstone(3).unwrap().reason,
            VdCloseReason::ClosedByPause
        );

        // 5. Transitioning allow_lockscreen_vd false -> true AND true -> false both tear down VDs
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        state
            .insert_vd_entry(sample_vd(3, "default", wgen, false))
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
            .insert_vd_entry(sample_vd(4, "locked", wgen, true))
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
    async fn vdhost_peer_allowlist_icon_dedup_surface_bootstrap_and_human_priority_control() {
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
        *state.test_vd_input_log.lock() = Some(Vec::new());
        *state.test_destroy_log.lock() = Some(Vec::new());
        *state.test_register_surface_calls.lock() = Some(Vec::new());

        let wgen = state.android.worker_generation();
        let mut vd3 = sample_vd(3, "bili", wgen, false);
        vd3.foreground_pkg = Some("tv.danmaku.bili".into());
        vd3.app_label = Some("哔哩哔哩".into());
        vd3.icon_sha256 = Some("sha_bili_abc".into());
        vd3.icon_png_b64 = Some("iVBORw0KGgoBILI=".into());
        state.insert_vd_entry(vd3).unwrap();
        state
            .insert_vd_entry(sample_vd(4, "settings", wgen, false))
            .unwrap();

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

        // 1. Initial VdStateEvent on VdHost carries icon PNG ONCE & surface host registered on handshake!
        let init_ev = vh.read_message(&mut vdhost_io).await.unwrap();
        match init_ev {
            IpcMessage::VdStateEvent {
                active_displays,
                icons,
                ..
            } => {
                assert_eq!(active_displays.len(), 2);
                assert_eq!(
                    icons.get("sha_bili_abc").map(String::as_str),
                    Some("iVBORw0KGgoBILI=")
                );
            }
            other => panic!("expected initial VdStateEvent on VdHost, got: {other:?}"),
        }
        assert!(state.health_status().await.vdhost_connected);
        assert_eq!(
            state
                .test_register_surface_calls
                .lock()
                .as_ref()
                .unwrap()
                .len(),
            1,
            "VdHost handshake with active VDs must bootstrap register-surface-host before initial VdStateEvent"
        );

        // 1b. Second VdStateEvent on SAME VdHost connection deduplicates already-sent icon!
        state.notify_vd_state_changed().await;
        let second_ev = vh.read_message(&mut vdhost_io).await.unwrap();
        match second_ev {
            IpcMessage::VdStateEvent { icons, .. } => {
                assert!(
                    icons.is_empty(),
                    "expected icon dedup on same VdHost connection, got {icons:?}"
                );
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
            (UiRpcCmd::DeleteRule, serde_json::json!({ "id": "r1" })),
            (
                UiRpcCmd::SubmitInboxNote,
                serde_json::json!({ "text": "spoof" }),
            ),
            (UiRpcCmd::ListInbox, serde_json::json!({})),
            (UiRpcCmd::DeleteEvent, serde_json::json!({ "id": 1 })),
            (
                UiRpcCmd::ClearInbox,
                serde_json::json!({ "only_consumed": false }),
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

        // 3. DestroyVd with remove_task=true forwards exact remove_task=true flag and pushes VdStateEvent
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "dst4".into(),
                cmd: UiRpcCmd::DestroyVd,
                payload: serde_json::json!({ "display_id": 4, "remove_task": true }),
            },
        )
        .await
        .unwrap();
        let (rdst4, mut evs_dst4) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        assert!(matches!(rdst4, IpcMessage::UiRpcResp { ok: true, .. }));
        if evs_dst4.is_empty() {
            evs_dst4.push(vh.read_message(&mut vdhost_io).await.unwrap());
        }
        assert!(matches!(evs_dst4[0], IpcMessage::VdStateEvent { .. }));
        assert_eq!(*state.test_destroy_log.lock(), Some(vec![(Some(4), true)]));
        // VdHost DestroyVd (Bubble dismiss / Disable_Bubble) records DismissedByUser tombstone!
        assert_eq!(
            state.recent_vd_tombstone(4).unwrap().reason,
            VdCloseReason::DismissedByUser
        );
        assert!(
            state
                .format_inactive_vd_error(4)
                .starts_with("VD_DISMISSED_BY_USER:")
        );
        // Re-insert VD 4 for remaining sibling isolation checks
        state
            .insert_vd_entry(sample_vd(4, "settings", wgen, false))
            .unwrap();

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
                    layout_id: None,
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
                    layout_id: None,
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
        assert!(
            evs_in2.is_empty(),
            "ACTION_MOVE must not flood VdStateEvent"
        );

        // Key + TextPaste work through VdInput
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "in3".into(),
                cmd: UiRpcCmd::VdInput,
                payload: serde_json::to_value(VdInputPayload {
                    layout_id: None,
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
                    layout_id: None,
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

        let recorded = state.test_vd_input_log.lock().clone().unwrap();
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

        // 5b. OpenDesktopPreview from VdHost (Bubble top pill) bumps preview_open_seq & focuses VD 3
        let mut vh_ev_sub = state.subscribe_vd_events();
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "odp_vh".into(),
                cmd: UiRpcCmd::OpenDesktopPreview,
                payload: serde_json::json!({ "display_id": 3 }),
            },
        )
        .await
        .unwrap();
        let (rodp_vh, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rodp_vh {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["preview_open_seq"], 1);
                assert_eq!(data["display_id"], 3);
            }
            other => panic!("expected ok OpenDesktopPreview resp from VdHost, got: {other:?}"),
        }
        let vh_pushed: serde_json::Value =
            serde_json::from_str(&vh_ev_sub.recv().await.unwrap()).unwrap();
        assert_eq!(vh_pushed["preview_open_seq"], 1);
        assert_eq!(vh_pushed["preview_focus_display_id"], 3);

        // 5c. RelaunchVdApp from VdHost (Bubble recovery button) clears app_exited and relaunches last pkg
        //     (simulate unlocked Display 0 since VD 3 has allow_lockscreen_vd=false!)
        {
            let mut win_map = std::collections::HashMap::new();
            win_map.insert(
                0,
                crate::gate::DeviceWindowState {
                    display_id: 0,
                    screen_on: true,
                    locked: false,
                    ce_unlocked: true,
                    foreground_pkg: "com.android.launcher3".into(),
                    foreground_activity: "com.android.launcher3/.QuickstepLauncher".into(),
                    visible_windows: vec![],
                    flag_secure: false,
                },
            );
            *state.test_window_states.lock() = Some(win_map);
        }
        *state.test_relaunch_log.lock() = Some(Vec::new());
        assert!(state.mark_vd_app_exited(3));
        assert!(state.active_vd(3).unwrap().app_exited);
        vh.write_message(
            &mut vdhost_io,
            &IpcMessage::UiRpc {
                req_id: "rel_app_3".into(),
                cmd: UiRpcCmd::RelaunchVdApp,
                payload: serde_json::json!({ "display_id": 3 }),
            },
        )
        .await
        .unwrap();
        let (rrel_app, _) = read_rpc_resp(&mut vh, &mut vdhost_io).await;
        match rrel_app {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["display_id"], 3);
                assert_eq!(data["package"], "tv.danmaku.bili");
            }
            other => panic!("expected ok RelaunchVdApp resp from VdHost, got: {other:?}"),
        }
        assert!(!state.active_vd(3).unwrap().app_exited);
        assert_eq!(
            *state.test_relaunch_log.lock(),
            Some(vec![(3, "tv.danmaku.bili".into())])
        );
        let vh_relaunch_ev: serde_json::Value =
            serde_json::from_str(&vh_ev_sub.recv().await.unwrap()).unwrap();
        assert_eq!(vh_relaunch_ev["active_displays"][0]["app_exited"], false);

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
                    icons.get("sha_bili_abc").map(String::as_str),
                    Some("iVBORw0KGgoBILI="),
                    "fresh VdHost reconnect must resend active VD icons"
                );
            }
            other => panic!("expected reconnect VdStateEvent, got: {other:?}"),
        }
        assert_eq!(
            state
                .test_register_surface_calls
                .lock()
                .as_ref()
                .unwrap()
                .len(),
            2,
            "fresh VdHost reconnect must re-register IVdSurface IBinder"
        );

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
            run_peer_ipc_session(daemon_io, secret, PeerRole::Bridge, &srv_state, &srv_cancel).await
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
        assert!(
            push_seen > 0,
            "expected interleaved VdStateEvents during RPC burst"
        );

        cancel.cancel();
        drop(b_write);
        drop(b_read);
        let _ = srv_task.await;
        state.store.shutdown();
    }

    #[tokio::test]
    async fn bridge_peer_inbox_management_list_delete_clear_roundtrip() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x68u8; 32]),
            vec![],
        )
        .unwrap();

        let id1 = match state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::Notification)
                    .package("com.tencent.mm".into())
                    .app_label("WeChat".into())
                    .conv_key("com.tencent.mm:g1".into())
                    .title("研发群".into())
                    .sender("User_1".into())
                    .text("Rust 架构升级完成".into())
                    .posted_at_ms(1_700_000_001_000)
                    .captured_at_ms(1_700_000_001_100)
                    .build(),
            )
            .await
            .unwrap()
        {
            InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
        };
        let id2 = match state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::ShareIntent)
                    .package("com.android.chrome".into())
                    .app_label("Chrome".into())
                    .conv_key("share:com.android.chrome".into())
                    .title("收藏网页".into())
                    .sender("self".into())
                    .text("mimalloc 性能测试报告".into())
                    .posted_at_ms(1_700_000_002_000)
                    .captured_at_ms(1_700_000_002_100)
                    .build(),
            )
            .await
            .unwrap()
        {
            InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
        };
        let id3 = match state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::ManualNote)
                    .package("manual".into())
                    .app_label("Local Note".into())
                    .conv_key("manual:inbox".into())
                    .title("随手记".into())
                    .sender("self".into())
                    .text("明早十点开会".into())
                    .posted_at_ms(1_700_000_003_000)
                    .captured_at_ms(1_700_000_003_100)
                    .build(),
            )
            .await
            .unwrap()
        {
            InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
        };
        let id4 = match state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::Notification)
                    .package("com.tencent.mm".into())
                    .app_label("WeChat".into())
                    .conv_key("com.tencent.mm:g2".into())
                    .title("运维群".into())
                    .sender("User_2".into())
                    .text("镜像已推送".into())
                    .posted_at_ms(1_700_000_004_000)
                    .captured_at_ms(1_700_000_004_100)
                    .build(),
            )
            .await
            .unwrap()
        {
            InsertOutcome::Inserted(id) | InsertOutcome::Duplicate(id) => id,
        };
        // Mark id1 as consumed so include_consumed & clear_inbox(only_consumed=true) can be tested
        state
            .store
            .consume_inbox(crate::storage::ConsumeInboxRequest {
                up_to_id: None,
                ids: Some(vec![id1]),
                package: None,
                conv_key: None,
                action: crate::storage::ConsumeInboxAction::MarkRead,
            })
            .await
            .unwrap();

        let secret = [0x88u8; 32];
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
        let _ = bridge.read_message(&mut bridge_io).await.unwrap();
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::HelloAck {
                    app_ver: "0.1.0".into(),
                    flavor: "root".into(),
                    bridge_uid: 10228,
                },
            )
            .await
            .unwrap();
        let _ = bridge.read_message(&mut bridge_io).await.unwrap(); // initial VdStateEvent

        // 1. ListInbox with null payload returns newest-first all 4 events (include_consumed defaults true!)
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "li1".into(),
                    cmd: UiRpcCmd::ListInbox,
                    payload: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        let (r_all, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match r_all {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                let ids: Vec<i64> = data["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|v| v["id"].as_i64().unwrap())
                    .collect();
                assert_eq!(ids, vec![id4, id3, id2, id1]);
                assert_eq!(data["has_more"], false);
                assert_eq!(data["total_events"], 4);
                assert_eq!(data["unread_events"], 3);
                assert_eq!(data["latest_id"], id4);
            }
            other => panic!("expected ok ListInbox resp, got: {other:?}"),
        }

        // 2. ListInbox with source + query + before_id + limit filters
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "li2".into(),
                    cmd: UiRpcCmd::ListInbox,
                    payload: serde_json::json!({
                        "source": "share_intent",
                        "query": "性能测试",
                        "include_consumed": false,
                        "limit": 10
                    }),
                },
            )
            .await
            .unwrap();
        let (r_filt, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match r_filt {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                let items = data["items"].as_array().unwrap();
                assert_eq!(items.len(), 1);
                assert_eq!(items[0]["id"].as_i64().unwrap(), id2);
            }
            other => panic!("expected filtered ListInbox resp, got: {other:?}"),
        }

        // 3. DeleteEvent with empty selectors fails cleanly
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "de_bad".into(),
                    cmd: UiRpcCmd::DeleteEvent,
                    payload: serde_json::json!({}),
                },
            )
            .await
            .unwrap();
        let (r_bad, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        assert!(matches!(r_bad, IpcMessage::UiRpcResp { ok: false, .. }));

        // 4. DeleteEvent single id removes id3 and updates event_count
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "de1".into(),
                    cmd: UiRpcCmd::DeleteEvent,
                    payload: serde_json::json!({ "id": id3 }),
                },
            )
            .await
            .unwrap();
        let (r_de1, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match r_de1 {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["deleted"], 1);
                assert_eq!(data["total_events"], 3);
                assert_eq!(data["unread_events"], 2);
            }
            other => panic!("expected ok DeleteEvent resp, got: {other:?}"),
        }
        assert_eq!(state.health_status().await.event_count, 3);

        // 5. ClearInbox with only_consumed=true deletes only consumed id1
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "ci1".into(),
                    cmd: UiRpcCmd::ClearInbox,
                    payload: serde_json::json!({ "only_consumed": true }),
                },
            )
            .await
            .unwrap();
        let (r_ci1, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match r_ci1 {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["deleted"], 1);
                assert_eq!(data["total_events"], 2);
                assert_eq!(data["unread_events"], 2);
            }
            other => panic!("expected ok ClearInbox(only_consumed) resp, got: {other:?}"),
        }

        // 6. ClearInbox with null payload clears all remaining rows
        bridge
            .write_message(
                &mut bridge_io,
                &IpcMessage::UiRpc {
                    req_id: "ci2".into(),
                    cmd: UiRpcCmd::ClearInbox,
                    payload: serde_json::Value::Null,
                },
            )
            .await
            .unwrap();
        let (r_ci2, _) = read_rpc_resp(&mut bridge, &mut bridge_io).await;
        match r_ci2 {
            IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            } => {
                assert_eq!(data["deleted"], 2);
                assert_eq!(data["total_events"], 0);
                assert_eq!(data["unread_events"], 0);
            }
            other => panic!("expected ok ClearInbox(all) resp, got: {other:?}"),
        }
        assert_eq!(state.health_status().await.event_count, 0);

        cancel.cancel();
        let _ = srv_task.await;
        state.store.shutdown();
    }

    #[tokio::test]
    async fn notif_title_and_conv_key_normalization_merges_unread_badges_and_supports_conv_keys_delete()
     {
        assert_eq!(normalize_notif_title("Dev 交流群"), "Dev 交流群");
        assert_eq!(normalize_notif_title("Dev 交流群(2条新消息)"), "Dev 交流群");
        assert_eq!(normalize_notif_title("Dev 交流群（3条消息）"), "Dev 交流群");
        assert_eq!(normalize_notif_title("Dev 交流群[4条]"), "Dev 交流群");
        for badge in [
            "（100条以上新消息）",
            "（100条以上新消息...",
            "（100条以上新消息…",
            "（100条以上新消息",
            "(100 条以上未读消息)",
            "【99+条新消息】",
            "（99＋条新消息）",
            "[99+ new messages]",
            "(2条新消息)（100条以上新消息）",
        ] {
            assert_eq!(normalize_notif_title(&format!("测试群 {badge}")), "测试群");
        }
        for name in [
            "测试群（100条以上新消息提醒设置）",
            "测试群（100条以上新消息）备份",
            "（100条以上新消息）",
            "测试群（100+）",
            "测试群（100条以上规则）",
        ] {
            assert_eq!(normalize_notif_title(name), name);
        }
        assert_eq!(
            normalize_notif_title("Dev 交流群【12条未读消息】"),
            "Dev 交流群"
        );
        assert_eq!(
            normalize_notif_title("Team Chat (5 new messages)"),
            "Team Chat"
        );
        assert_eq!(
            normalize_notif_title("Team Chat (1 new message)"),
            "Team Chat"
        );
        assert_eq!(
            normalize_notif_title("Dev 交流群 (2026)"),
            "Dev 交流群 (2026)"
        );
        assert_eq!(normalize_notif_title("(2条新消息)"), "(2条新消息)");
        assert_eq!(
            normalize_notif_conv_key(
                "com.tencent.mobileqq",
                "Dev 交流群(2条新消息)",
                "Dev 交流群",
                "com.tencent.mobileqq:Dev 交流群(2条新消息)",
            ),
            "com.tencent.mobileqq:Dev 交流群"
        );
        assert_eq!(
            normalize_notif_conv_key(
                "com.tencent.mm",
                "群聊",
                "群聊",
                "com.tencent.mm:wxid_opaque_123",
            ),
            "com.tencent.mm:wxid_opaque_123"
        );

        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x69u8; 32]),
            vec![CaptureRule {
                id: "qq_test_group".into(),
                package: "com.tencent.mobileqq".into(),
                title_regex: Some("^Dev 交流群$".into()),
                body_regex: None,
                action: RuleAction::CaptureOnly,
                pseudonymize: true,
                enabled: true,
            }],
        )
        .unwrap();

        // Post 3 QQ notifications with unread-badge suffixes -> all merge into ONE conv_key & clean title
        for (idx, (raw_title, body)) in [
            ("Dev 交流群", "消息一"),
            ("Dev 交流群(2条新消息)", "消息二"),
            ("Dev 交流群（100条以上新消息）", "消息三"),
        ]
        .into_iter()
        .enumerate()
        {
            let resp = handle_peer_message(
                &state,
                PeerRole::Capture,
                IpcMessage::NotifPosted {
                    req_id: format!("qq_{idx}"),
                    key: format!("0|com.tencent.mobileqq|{idx}"),
                    package: "com.tencent.mobileqq".into(),
                    app_label: "QQ".into(),
                    conv_key: format!("com.tencent.mobileqq:{raw_title}"),
                    title: raw_title.into(),
                    sender: "小陈".into(),
                    text: body.into(),
                    category: Some("msg".into()),
                    is_group: true,
                    posted_at_ms: 1_700_000_000_000 + idx as i64 * 1000,
                    messages: vec![],
                },
            )
            .await;
            assert!(matches!(
                resp,
                Some(IpcMessage::NotifDecision {
                    action: RuleAction::CaptureOnly,
                    ..
                })
            ));
        }

        // Also seed a legacy fragmented row directly in storage to test multi-conv_keys deletion
        state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::Notification)
                    .package("com.tencent.mobileqq".into())
                    .app_label("QQ".into())
                    .conv_key("com.tencent.mobileqq:Dev 交流群(4条新消息)".into())
                    .title("Dev 交流群(4条新消息)".into())
                    .sender("小陈".into())
                    .is_group(true)
                    .pseudonymize(true)
                    .text("旧版未归并消息".into())
                    .posted_at_ms(1_700_000_005_000)
                    .captured_at_ms(1_700_000_005_100)
                    .build(),
            )
            .await
            .unwrap();

        let listed = state
            .store
            .list_inbox(ListInboxPayload {
                after_id: None,
                since_ms: None,
                until_ms: None,
                is_group: None,
                group_by_thread: false,
                thread_id: None,
                package: Some("com.tencent.mobileqq".into()),
                source: None,
                query: None,
                include_consumed: true,
                before_id: None,
                limit: 50,
            })
            .await
            .unwrap();
        assert_eq!(listed.items.len(), 4);
        let normalized_items: Vec<_> = listed
            .items
            .iter()
            .filter(|e| e.conv_key == "com.tencent.mobileqq:Dev 交流群")
            .collect();
        assert_eq!(normalized_items.len(), 3);
        assert!(normalized_items.iter().all(|e| e.title == "Dev 交流群"));
        // Offline Prism list_inbox preserves real speaker name "小陈"!
        assert!(normalized_items.iter().all(|e| e.sender == "小陈"));

        // MCP read paths (query_notifications, list_conversations, get_conversation) MUST
        // pseudonymize to a single deterministic `User_xxxxxxxx` across the normalized conv_key
        // and NEVER expose "小陈"!
        let mcp_q = state
            .store
            .query_notifications(
                crate::storage::EventQuery::builder()
                    .conv_key("com.tencent.mobileqq:Dev 交流群".into())
                    .include_consumed(true)
                    .build(),
            )
            .await
            .unwrap();
        // The local legacy key remains selectable for deletion. The remote
        // projection and the inbox must not split off its history.
        assert_eq!(mcp_q.items.len(), 4);
        let pseudo = mcp_q.items[0].sender.clone();
        assert!(pseudo.starts_with("User_") && pseudo.len() == 13);
        assert!(mcp_q.items.iter().all(|e| e.sender == pseudo));
        let mcp_convs = state
            .store
            .list_conversations(Some("com.tencent.mobileqq".into()), true, None, 10)
            .await
            .unwrap();
        assert_eq!(mcp_convs.len(), 1);
        assert_eq!(mcp_convs[0].conv_key, "com.tencent.mobileqq:Dev 交流群");
        assert_eq!(mcp_convs[0].last_sender, pseudo);
        let mcp_thread = state
            .store
            .get_conversation("com.tencent.mobileqq:Dev 交流群".into(), 10)
            .await
            .unwrap();
        assert_eq!(mcp_thread.len(), 4);
        assert!(mcp_thread.iter().all(|e| e.sender == pseudo));

        // Delete normalized + legacy fragmented conv_keys in a single Bridge UiRpc DeleteEvent!
        let del_resp = handle_peer_message(
            &state,
            PeerRole::Bridge,
            IpcMessage::UiRpc {
                req_id: "del_conv_keys".into(),
                cmd: UiRpcCmd::DeleteEvent,
                payload: serde_json::json!({
                    "conv_keys": [
                        "com.tencent.mobileqq:Dev 交流群",
                        "com.tencent.mobileqq:Dev 交流群(4条新消息)"
                    ]
                }),
            },
        )
        .await;
        match del_resp {
            Some(IpcMessage::UiRpcResp {
                ok: true,
                data: Some(data),
                ..
            }) => {
                assert_eq!(data["deleted"], 4);
                assert_eq!(data["total_events"], 0);
                assert_eq!(data["unread_events"], 0);
            }
            other => panic!("expected ok DeleteEvent(conv_keys) resp, got: {other:?}"),
        }

        state.store.shutdown();
    }
}

#[cfg(test)]
mod regressions {
    use super::*;
    use crate::storage::EventQuery;
    use phone_mcp_core::config::{DaemonConfig, ModePaths};

    #[test]
    fn manager_requires_both_the_paired_key_and_the_current_binder_process() {
        let paired = [0x55u8; 32];
        let bound = manager_pairing_key(&paired, &[1; 32]);
        assert_eq!(
            hex_encode(bound.as_ref()),
            "f2f132b6e7c39b7ea60030041332645234f5d22102797c396aeb6576d4053ea9"
        );
        let session = |key: &[u8; 32]| derive_shell_key(key, PeerRole::Bridge, &[1; 32], &[2; 32]);
        assert_ne!(session(&bound), session(&paired));
        assert_ne!(
            session(&bound),
            session(&manager_pairing_key(&paired, &[2; 32]))
        );
        assert_ne!(
            session(&bound),
            session(&manager_pairing_key(&[0; 32], &[1; 32]))
        );
    }

    #[tokio::test]
    async fn shell_connections_have_independent_traffic_keys() {
        let secret = [0x55u8; 32];
        let mut last = None;
        for role in [
            PeerRole::Bridge,
            PeerRole::Bridge,
            PeerRole::VdHost,
            PeerRole::Capture,
        ] {
            let (mut daemon, mut app) = tokio::io::duplex(128);
            let peer = async {
                let mut hello = [0; 36];
                app.read_exact(&mut hello).await.unwrap();
                assert_eq!(&hello[..4], b"PMS1");
                app.write_all(b"PMS1").await.unwrap();
                app.write_all(&[7; 32]).await.unwrap();
                derive_shell_key(&secret, role, hello[4..].try_into().unwrap(), &[7; 32])
            };
            let (actual, expected) =
                tokio::join!(shell_session_key(&mut daemon, &secret, role), peer);
            assert_eq!(actual.unwrap(), expected);
            assert_ne!(last.as_ref(), Some(&expected));
            last = Some(expected);
        }
        assert_eq!(
            hex_encode(derive_shell_key(&secret, PeerRole::Bridge, &[0; 32], &[1; 32]).as_ref()),
            "76a881a604564c1b418d4f686b35441f6578d5f4587c33206bc03ecc2f7df918"
        );
        assert_eq!(
            hex_encode(derive_shell_key(&secret, PeerRole::VdHost, &[0; 32], &[1; 32]).as_ref()),
            "fe894b2b71f2fbe7e1233e67190cb62b3e98b71c6e77f4e50dfcd01d5c8b3709"
        );
    }

    #[tokio::test]
    async fn pauses_survive_restart_and_invalidate_inflight_work() {
        let (_dir, state) = fixture();
        let old = state.act_permit().unwrap();
        let waiting = state.act_commit(CancellationToken::new()).unwrap();
        state.set_kill_switch(KillSwitch {
            act_paused: true,
            capture_paused: true,
            allow_lockscreen_vd: true,
            ..KillSwitch::default()
        });
        assert!(old.is_cancelled() && state.act_permit().is_err());
        let paths = state.paths.clone();
        state.store.shutdown();
        drop(state);
        let reopened = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55; 32]),
            vec![],
        )
        .unwrap();
        let ks = reopened.kill_switch();
        assert!(ks.act_paused && ks.capture_paused && !ks.allow_lockscreen_vd);
        reopened.set_kill_switch(KillSwitch::default());
        assert!(reopened.act_permit().is_ok() && old.is_cancelled());
        assert!(
            waiting
                .run::<()>(|| panic!("cancelled write was executed"))
                .is_err()
        );
    }

    fn fixture() -> (tempfile::TempDir, DaemonState) {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let rule = CaptureRule {
            id: "fixture".into(),
            package: "test.example".into(),
            title_regex: None,
            body_regex: None,
            action: RuleAction::CaptureAndDismiss,
            pseudonymize: true,
            enabled: true,
        };
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55; 32]),
            vec![rule],
        )
        .unwrap();
        (dir, state)
    }

    #[tokio::test]
    async fn private_inventory_and_decisions_require_verified_manager() {
        let (_dir, mut state) = fixture();
        for cmd in [
            UiRpcCmd::ListLauncherApps,
            UiRpcCmd::ManageAppPolicies,
            UiRpcCmd::InspectWifi,
            UiRpcCmd::PreviewTap,
            UiRpcCmd::StartLan,
            UiRpcCmd::StopLan,
            UiRpcCmd::ListApprovalHistory,
            UiRpcCmd::ClearApprovalHistory,
            UiRpcCmd::DecideOperation,
            UiRpcCmd::ListTemporaryGrants,
            UiRpcCmd::EndTemporaryConnection,
            UiRpcCmd::EndTemporaryGrants,
        ] {
            for (role, mode, error) in [
                (PeerRole::Bridge, RuntimeMode::Shell, "IPC_CMD_FORBIDDEN"),
                (PeerRole::Capture, RuntimeMode::Root, "IPC_CMD_FORBIDDEN"),
                (PeerRole::VdHost, RuntimeMode::Root, "IPC_CMD_FORBIDDEN"),
                // No Android Keyguard on this host. Unknown must fail closed.
                (PeerRole::Bridge, RuntimeMode::Root, "PHONE_LOCKED"),
            ] {
                state.mode = mode;
                let reply =
                    handle_ui_rpc(&state, role, "test".into(), cmd, serde_json::json!({})).await;
                assert!(
                    matches!(reply, IpcMessage::UiRpcResp {ok:false, error:Some(e), data:None,..} if e.starts_with(error))
                );
            }
        }
    }

    #[tokio::test]
    async fn manager_status_only_reports_known_battery_state_and_keeps_unread_private() {
        let (_dir, state) = fixture();
        let status = |role| {
            handle_ui_rpc(
                &state,
                role,
                "check".into(),
                UiRpcCmd::GetStatus,
                serde_json::json!({}),
            )
        };
        let IpcMessage::UiRpcResp {
            data: Some(manager),
            ..
        } = status(PeerRole::Bridge).await
        else {
            panic!("missing Manager status");
        };
        assert_eq!(manager["unread_events"], 0);
        assert!(manager["capture_battery_exempt"].is_null());
        state.set_peer_connected(
            PeerRole::Capture,
            BridgeConnInfo {
                connected: true,
                ..Default::default()
            },
        );
        state.capture_status(true, false, 0);
        let IpcMessage::UiRpcResp {
            data: Some(manager),
            ..
        } = status(PeerRole::Bridge).await
        else {
            panic!("missing Capture report");
        };
        assert_eq!(manager["capture_battery_exempt"], false);
        let IpcMessage::UiRpcResp {
            data: Some(display),
            ..
        } = status(PeerRole::VdHost).await
        else {
            panic!("missing Display status");
        };
        assert!(display.get("unread_events").is_none());
        assert!(display.get("capture_battery_exempt").is_none());
        assert!(
            serde_json::to_value(state.health_status().await)
                .unwrap()
                .get("unread_events")
                .is_none()
        );
    }

    #[tokio::test]
    async fn capture_can_only_ingest_and_report_status() {
        let (_dir, state) = fixture();
        state.set_peer_connected(
            PeerRole::Capture,
            BridgeConnInfo {
                connected: true,
                ..Default::default()
            },
        );
        let (tx, mut rx) = mpsc::unbounded_channel();
        state.set_peer_push_tx(PeerRole::Capture, Some(tx));
        for cmd in [
            UiRpcCmd::GetStatus,
            UiRpcCmd::ClearQueuedShares,
            UiRpcCmd::ListInbox,
            UiRpcCmd::ClearInbox,
            UiRpcCmd::DeleteEvent,
            UiRpcCmd::SetKillSwitch,
            UiRpcCmd::UpsertRule,
            UiRpcCmd::VdInput,
            UiRpcCmd::VdResize,
            UiRpcCmd::DestroyVd,
        ] {
            let response = handle_peer_message(
                &state,
                PeerRole::Capture,
                IpcMessage::UiRpc {
                    req_id: "forbidden".into(),
                    cmd,
                    payload: serde_json::json!({}),
                },
            )
            .await;
            assert!(
                matches!(response, Some(IpcMessage::UiRpcResp {ok:false,error:Some(e),..})
                if e.starts_with("IPC_CMD_FORBIDDEN"))
            );
        }
        let status = IpcMessage::CaptureStatus {
            listener_connected: true,
            battery_opt_ignored: true,
            queued_shares: 2,
        };
        for role in [PeerRole::Bridge, PeerRole::VdHost] {
            handle_peer_message(&state, role, status.clone()).await;
            assert!(!state.health_status().await.listener_connected);
        }
        handle_peer_message(&state, PeerRole::Capture, status).await;
        assert!(state.health_status().await.listener_connected);
        assert_eq!(state.capture_meta(), (true, Some(2)));
        state.notify_vd_state_changed().await;
        assert!(rx.try_recv().is_err());
        let clear = state.clear_queued_shares();
        let acknowledge = async {
            let IpcMessage::ClearShareQueue { req_id } = rx.recv().await.unwrap() else {
                panic!()
            };
            let ack = IpcMessage::ShareQueueCleared { req_id, ok: true };
            handle_peer_message(&state, PeerRole::Bridge, ack.clone()).await;
            assert!(state.clear_queued_shares().await.is_err());
            handle_peer_message(&state, PeerRole::Capture, ack).await;
        };
        let (result, _) = tokio::join!(clear, acknowledge);
        result.unwrap();
        state.set_peer_connected(PeerRole::Capture, BridgeConnInfo::default());
        assert!(state.clear_queued_shares().await.is_err());
        assert!(!state.health_status().await.listener_connected);
        assert_eq!(state.capture_meta(), (false, None));
    }

    #[tokio::test]
    async fn only_capture_can_submit_android_shares() {
        let (_dir, state) = fixture();
        let share = IpcMessage::ShareIngested {
            req_id: "test".into(),
            source_pkg: "test.example".into(),
            title: None,
            text: "synthetic share".into(),
            url: None,
            shared_at_ms: now_epoch_ms(),
        };
        for role in [PeerRole::Bridge, PeerRole::VdHost, PeerRole::Capture] {
            let response = handle_peer_message(&state, role, share.clone()).await;
            assert!(
                matches!(response,Some(IpcMessage::ShareAck{ok,..}) if ok==(role==PeerRole::Capture))
            );
        }
        assert_eq!(state.health_status().await.event_count, 1);
    }

    async fn post(state: &DaemonState, title: &str, sender: &str) -> RuleAction {
        let msg = IpcMessage::NotifPosted {
            req_id: "1".into(),
            key: "fixture".into(),
            package: "test.example".into(),
            app_label: "test".into(),
            conv_key: format!("test.example:{title}"),
            title: title.into(),
            sender: sender.into(),
            text: "fixture".into(),
            category: None,
            is_group: false,
            posted_at_ms: now_epoch_ms(),
            messages: vec![],
        };
        let Some(IpcMessage::NotifDecision { action, .. }) =
            handle_peer_message(state, PeerRole::Capture, msg).await
        else {
            panic!()
        };
        action
    }

    #[tokio::test]
    async fn disconnected_client_cannot_commit_pending_inbox_write() {
        let (_dir, state) = fixture();
        post(&state, "title", "sender").await;
        let token = CancellationToken::new();
        let permit = state.act_commit(token.clone()).unwrap();
        let req = crate::storage::ConsumeInboxRequest {
            up_to_id: Some(i64::MAX),
            ids: None,
            package: None,
            conv_key: None,
            action: crate::storage::ConsumeInboxAction::MarkRead,
        };
        token.cancel();
        let error = state
            .store
            .consume_with_permit(req.clone(), permit)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("CLIENT_DISCONNECTED"));
        let other = state.act_commit(CancellationToken::new()).unwrap();
        let response = state.store.consume_with_permit(req, other).await.unwrap();
        assert_eq!(response.affected_count, 1);
    }

    #[tokio::test]
    async fn capture_snapshots_merge_without_losing_repeated_messages() {
        use phone_mcp_core::ipc::{ListInboxPayload, NotifSubMsg};
        let (_dir, state) = fixture();
        let post_batch = |title: &str, posted_at_ms, lines: &[(&str, &str, i64)]| {
            let messages = lines
                .iter()
                .map(|(sender, text, timestamp_ms)| NotifSubMsg {
                    sender: Some((*sender).into()),
                    text: (*text).into(),
                    timestamp_ms: *timestamp_ms,
                })
                .collect();
            let msg = IpcMessage::NotifPosted {
                req_id: "batch".into(),
                key: title.into(),
                package: "test.example".into(),
                app_label: "Synthetic".into(),
                conv_key: format!("test.example:{title}"),
                title: title.into(),
                sender: "test".into(),
                text: "summary only".into(),
                category: None,
                is_group: true,
                posted_at_ms,
                messages,
            };
            handle_peer_message(&state, PeerRole::Capture, msg)
        };
        // InboxStyle repeats the earlier tail with a new shared posting time.
        let first = [("甲", "一", 100), ("乙", "二", 100)];
        let next = [("乙", "二", 200), ("乙", "二", 200), ("甲", "三", 200)];
        post_batch("测试群 (2条消息)", 100, &first).await;
        post_batch("测试群 (4条消息)", 200, &next).await;
        post_batch("测试群", 200, &next).await;
        // MessagingStyle repeats a snapshot with stable per-message timestamps.
        let chat = [
            ("Test A", "ok", 301),
            ("Test A", "ok", 302),
            ("Test B", "yes", 303),
        ];
        post_batch("Project", 400, &chat[..2]).await;
        post_batch("Project", 500, &chat).await;
        post_batch("Project", 600, &chat).await;
        let query = ListInboxPayload {
            is_group: Some(true),
            limit: 20,
            ..Default::default()
        };
        let inbox = state.store.list_inbox(query.clone()).await.unwrap();
        let actual: Vec<_> = inbox.items.iter().rev().map(|m| m.text.as_str()).collect();
        assert_eq!(actual, ["一", "二", "二", "三", "ok", "ok", "yes"]);
        let threads = state
            .store
            .list_inbox(ListInboxPayload {
                group_by_thread: true,
                ..query
            })
            .await
            .unwrap()
            .threads
            .unwrap();
        assert_eq!(threads.iter().map(|t| t.count).collect::<Vec<_>>(), [3, 4]);
    }

    #[tokio::test]
    async fn review_private_notification() {
        let (_dir, state) = fixture();
        let name = "测试昵称";
        post(&state, name, name).await;
        let q = state
            .store
            .query_notifications(EventQuery::builder().build())
            .await
            .unwrap();
        assert_eq!(q.items.len(), 1);
        let e = &q.items[0];
        let mut hits = vec![];
        for word in ["测试昵称", "昵称"] {
            let q = state
                .store
                .query_notifications(EventQuery::builder().fts_query(word.into()).build())
                .await
                .unwrap();
            hits.push(q.items.len());
        }
        assert_eq!(
            (e.title.contains(name), e.conv_key.contains(name), hits),
            (false, false, vec![0, 0]),
            "sender={}",
            e.sender
        );
        let key = e.conv_key.clone();
        let paths = state.paths.clone();
        state.store.shutdown();
        drop(state);
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x55; 32]),
            vec![],
        )
        .unwrap();
        let convs = state
            .store
            .list_conversations(None, true, None, 20)
            .await
            .unwrap();
        assert_eq!(convs[0].conv_key, key);
        assert!(!convs[0].title.contains(name));
        let thread = state.store.get_conversation(key.clone(), 20).await.unwrap();
        assert_eq!(thread.len(), 1);
        assert_eq!(thread[0].sender, e.sender);
        assert!(
            state
                .store
                .get_conversation(format!("test.example:{name}"), 20)
                .await
                .unwrap()
                .is_empty()
        );
        let resp = state
            .store
            .consume_with_permit(
                crate::storage::ConsumeInboxRequest {
                    up_to_id: Some(e.id),
                    ids: None,
                    package: None,
                    conv_key: Some(key),
                    action: crate::storage::ConsumeInboxAction::MarkRead,
                },
                state.act_commit(CancellationToken::new()).unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.affected_count, 1);
    }

    #[tokio::test]
    async fn review_prefixed_name() {
        let (_dir, state) = fixture();
        let name = "User_TestName";
        post(&state, "fixture", name).await;
        let q = state
            .store
            .query_notifications(EventQuery::builder().build())
            .await
            .unwrap();
        assert_ne!(q.items[0].sender, name);
    }

    #[tokio::test]
    async fn review_failed_store_keeps_notification() {
        let (_dir, state) = fixture();
        state.store.shutdown();
        assert!(state.store.stats().await.is_err());
        assert_ne!(
            post(&state, "test", "test").await,
            RuleAction::CaptureAndDismiss
        );
    }

    #[tokio::test]
    async fn review_rule_save_failure() {
        let (_dir, state) = fixture();
        std::fs::create_dir_all(&state.paths.rules_path).unwrap();
        let mut r = state.list_rules().pop().unwrap();
        r.enabled = false;
        assert!(state.upsert_rule(r).is_err());
        assert!(state.list_rules()[0].enabled);
    }

    #[test]
    fn review_adjacent_redaction() {
        let out = redact_sensitive_text("13800000001，13900000002");
        assert_eq!(out, "[REDACTED_PHONE]，[REDACTED_PHONE]");
    }

    #[test]
    fn review_missing_window_data() {
        use crate::gate::*;
        let (foreground_pkg, foreground_activity) = parse_foreground_for_display("", 0);
        let visible_windows = parse_windows("").unwrap();
        let state = DeviceWindowState {
            display_id: 0,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg,
            foreground_activity,
            visible_windows,
            flag_secure: false,
        };
        assert_ne!(
            evaluate_gate(
                &state,
                phone_mcp_core::safety::is_hard_denied_package,
                phone_mcp_core::safety::is_sensitive_activity
            ),
            GateDecision::Allow
        );
    }
}
