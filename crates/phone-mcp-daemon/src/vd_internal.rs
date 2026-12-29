use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use anyhow::{Result, bail};
use axum::body::Body;
use axum::response::Response;
use base64::Engine as _;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::{Body as HttpBody, Bytes, Frame, Incoming};
use parking_lot::Mutex as SyncMutex;
use phone_mcp_core::pqc::{hex_encode, random_bytes};
use phone_mcp_core::safety;
use phone_mcp_core::types::{TlsSessionAuth, VdTouchAction};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::sync::mpsc;

use crate::gate;
use crate::state::approval::ConnectionPermit;
use crate::state::{DaemonState, HUMAN_YIELD_DURATION_MS, StreamStopReason, VdCloseReason};

pub const PMV1_MAGIC: &[u8; 4] = b"PMV1";
pub const PMV1_HEADER_LEN: usize = 16;
pub const PMV1_PACKET_HEADER_LEN: usize = 20;
pub const PMV1_MAX_PAYLOAD_LEN: usize = 4 * 1024 * 1024;
pub const PMV1_FLAG_DIMENSION_CHANGE: u32 = 0x04;
pub const PMV1_FLAG_PAUSED_SENSITIVE: u32 = 0x08;

const INTERNAL_INPUT_MAX_BODY_BYTES: usize = 64 * 1024;
const INTERNAL_COMMIT_TEXT_MAX_BYTES: usize = 4_096;
const INTERNAL_ICON_MAX_BYTES: usize = 256 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";
const SSE_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
const STREAM_GATE_RECHECK_INTERVAL: Duration = Duration::from_millis(600);

/// Strictly allowlisted Android keycodes accepted on `POST /internal/vd/{display_id}/input`.
pub const INTERNAL_VD_ALLOWED_KEYCODES: &[u32] = &[
    4,   // BACK
    3,   // HOME
    67,  // DEL
    112, // FORWARD_DEL
    66,  // ENTER
    61,  // TAB
    111, // ESCAPE
    19,  // DPAD_UP
    20,  // DPAD_DOWN
    21,  // DPAD_LEFT
    22,  // DPAD_RIGHT
    122, // MOVE_HOME
    123, // MOVE_END
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InternalVdRoute {
    Events,
    Stream(u32),
    Input(u32),
    Icon(u32),
    InvalidDisplayId,
}

/// Match `/internal/vd/events`, `/internal/vd/{id}/stream`, `/internal/vd/{id}/input`, or `/internal/vd/{id}/icon`.
/// Returns `None` for any other path (preserving 404 on legacy `/internal/vd/.../frame`).
pub fn parse_internal_vd_route(path: &str) -> Option<InternalVdRoute> {
    if path == "/internal/vd/events" {
        return Some(InternalVdRoute::Events);
    }
    let rest = path.strip_prefix("/internal/vd/")?;
    let (id_str, tail) = rest.split_once('/')?;
    if tail != "stream" && tail != "input" && tail != "icon" {
        return None;
    }
    match id_str.parse::<u32>() {
        Ok(id) if id > 0 => Some(match tail {
            "stream" => InternalVdRoute::Stream(id),
            "input" => InternalVdRoute::Input(id),
            "icon" => InternalVdRoute::Icon(id),
            _ => unreachable!(),
        }),
        _ => Some(InternalVdRoute::InvalidDisplayId),
    }
}

/// Zero-dependency streaming `http_body::Body` backed by a bounded `tokio::sync::mpsc::Receiver`.
struct ChannelBody {
    rx: mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>,
}

impl HttpBody for ChannelBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        self.rx.poll_recv(cx)
    }
}

fn json_error(status: StatusCode, msg: impl AsRef<str>) -> Response {
    let body = serde_json::json!({
        "error": msg.as_ref(),
        "status": status.as_u16(),
    })
    .to_string();
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap()
}

fn json_ok(val: serde_json::Value) -> Response {
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(val.to_string()))
        .unwrap()
}

/// Encode a 20-byte `PMV1` `FLAG_PAUSED_SENSITIVE` (`0x08`, `payload_len=0`) packet.
pub fn encode_pmv1_paused_sensitive_packet(width: u32) -> [u8; PMV1_PACKET_HEADER_LEN] {
    let mut buf = [0u8; PMV1_PACKET_HEADER_LEN];
    buf[8..12].copy_from_slice(&PMV1_FLAG_PAUSED_SENSITIVE.to_be_bytes());
    buf[12..16].copy_from_slice(&width.to_be_bytes());
    buf
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamQueryParams {
    pub codec: String,
    pub bitrate: u32,
    pub fps: u32,
}

pub fn parse_stream_query(query: Option<&str>) -> Result<StreamQueryParams> {
    let mut codec = "h264".to_string();
    let mut bitrate = 6_000_000u32;
    let mut fps = 60u32;
    if let Some(q) = query {
        for pair in q.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            match k {
                "codec" => {
                    let c = v.trim().to_ascii_lowercase();
                    if c != "h264" && c != "hevc" {
                        bail!("unsupported codec '{v}' (expected 'h264' or 'hevc')");
                    }
                    codec = c;
                }
                "bitrate" => {
                    let b = v
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("invalid bitrate '{v}'"))?;
                    bitrate = b.clamp(500_000, 20_000_000);
                }
                "fps" => {
                    let f = v
                        .trim()
                        .parse::<u32>()
                        .map_err(|_| anyhow::anyhow!("invalid fps '{v}'"))?;
                    fps = f.clamp(10, 60);
                }
                _ => {}
            }
        }
    }
    Ok(StreamQueryParams {
        codec,
        bitrate,
        fps,
    })
}

/// Evaluate Layer 1 sensitive/bank blacklist + Layer 2 `FLAG_SECURE`/lockscreen gate on `display_id`.
/// Uses `DaemonState::test_window_states` in unit tests so macOS tests execute the exact same
/// `gate::evaluate_display_gate` production logic without requiring `/system/bin/dumpsys`.
pub(crate) async fn check_internal_vd_gate(
    state: &DaemonState,
    display_id: u32,
    stream: Option<u64>,
    viewer: Option<&ConnectionPermit>,
) -> Result<()> {
    let _layout = state.read_layout(display_id).await;
    let permit = state.act_permit()?;
    if state.kill_switch().act_paused {
        bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
    }
    let Some(vd) = state.active_vd(display_id) else {
        bail!("{}", state.format_inactive_vd_error(display_id));
    };
    if let Some(help) = &vd.input.help {
        let Some(viewer) = viewer.filter(|c| help.may_stream(Some(c), &vd)) else {
            bail!("OWNER_ASSISTANCE");
        };
        viewer.check(state)?;
    }
    if let Some(ref fg) = vd.foreground_pkg
        && (safety::is_hard_denied_package(fg) || state.check_app(fg).is_err())
    {
        bail!("BLOCKED_SENSITIVE_CONTEXT: sensitive foreground '{fg}' on display {display_id}");
    }
    let effective_lockscreen = state.effective_vd_allow_lockscreen(display_id);

    #[cfg(test)]
    if let Some(mock_win) = state
        .test_window_states
        .lock()
        .as_ref()
        .and_then(|m| m.get(&display_id).cloned())
    {
        state.check_window_apps(&mock_win)?;
        if (vd.input.help.is_some()
            || (stream.is_none() && viewer.is_none() && state.has_app_limits()))
            && vd.foreground_pkg.as_ref() != Some(&mock_win.foreground_pkg)
        {
            bail!("OWNER_ASSISTANCE");
        }
        return match gate::evaluate_display_gate(
            &mock_win,
            Some(display_id),
            effective_lockscreen,
            safety::is_hard_denied_package,
            safety::is_sensitive_activity,
        ) {
            gate::GateDecision::Allow => state.publish_gate_check(&vd, stream, &permit),
            gate::GateDecision::Block { reason } => bail!("{reason}"),
        };
    }

    let window =
        gate::check_display_context(display_id, Some(display_id), effective_lockscreen).await?;
    state.check_window_apps(&window)?;
    if (vd.input.help.is_some() || (stream.is_none() && viewer.is_none() && state.has_app_limits()))
        && vd.foreground_pkg.as_ref() != Some(&window.foreground_pkg)
    {
        bail!("OWNER_ASSISTANCE");
    }
    state.publish_gate_check(&vd, stream, &permit)
}

/// Dispatch `/internal/vd/events`, `/internal/vd/{id}/stream`, or `/internal/vd/{id}/input`.
/// Strictly requires `ClientRole::Act` (`403 Forbidden` for `client-readonly` BEFORE inspecting VD IDs).
pub async fn dispatch_internal_vd_route(
    route: InternalVdRoute,
    req: Request<Incoming>,
    state: DaemonState,
    auth: TlsSessionAuth,
    connection: crate::state::approval::ConnectionPermit,
) -> Response {
    if !auth.role.allows_act() {
        return json_error(
            StatusCode::FORBIDDEN,
            "client certificate role does not permit /internal/vd endpoints",
        );
    }
    match route {
        InternalVdRoute::Stream(id) | InternalVdRoute::Input(id) | InternalVdRoute::Icon(id)
            if !state.can_access_display(id) =>
        {
            json_error(StatusCode::NOT_FOUND, "INVALID_DISPLAY_ID")
        }
        InternalVdRoute::InvalidDisplayId => json_error(
            StatusCode::BAD_REQUEST,
            "INVALID_DISPLAY_ID: display_id must be > 0",
        ),
        InternalVdRoute::Input(id) | InternalVdRoute::Icon(id) if state.help_in_progress(id) => {
            json_error(StatusCode::FORBIDDEN, "OWNER_ASSISTANCE")
        }
        InternalVdRoute::Events => handle_vd_events(req, state).await,
        InternalVdRoute::Stream(display_id) => {
            // This header only declares UI capability. Authorization is bound to the
            // original live connection by the phone, never to a request header.
            let viewer = req
                .headers()
                .get("x-prism-viewer")
                .is_some_and(|v| v == "1")
                .then_some(connection);
            handle_vd_stream(req, state, display_id, viewer).await
        }
        InternalVdRoute::Input(display_id) => {
            handle_vd_input(req, state, display_id, connection).await
        }
        InternalVdRoute::Icon(display_id) => handle_vd_icon(req, state, display_id).await,
    }
}

/// `GET /internal/vd/{display_id}/icon` — serve cached raw PNG app icon for an active managed VD.
/// Strictly `ClientRole::Act` (checked in dispatcher), `GET` only, Layer 1 deny-list checked,
/// PNG magic + `<= 256 KiB` validated.
async fn handle_vd_icon(req: Request<Incoming>, state: DaemonState, display_id: u32) -> Response {
    if req.method() != http::Method::GET {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "expected GET");
    }
    let Some(vd) = state.active_vd(display_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            state.format_inactive_vd_error(display_id),
        );
    };
    if vd.input.help.is_some() {
        return json_error(StatusCode::FORBIDDEN, "OWNER_ASSISTANCE");
    }
    if let Some(ref fg) = vd.foreground_pkg
        && (safety::is_hard_denied_package(fg) || state.check_app(fg).is_err())
    {
        return json_error(
            StatusCode::FORBIDDEN,
            format!(
                "BLOCKED_SENSITIVE_CONTEXT: sensitive foreground '{fg}' on display {display_id}"
            ),
        );
    }
    let Some(b64) = vd
        .icon_png_b64
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return json_error(
            StatusCode::NOT_FOUND,
            format!("no cached app icon for virtual display {display_id}"),
        );
    };
    let png = match base64::engine::general_purpose::STANDARD.decode(b64) {
        Ok(bytes)
            if bytes.len() >= PNG_MAGIC.len()
                && bytes.len() <= INTERNAL_ICON_MAX_BYTES
                && &bytes[..PNG_MAGIC.len()] == PNG_MAGIC =>
        {
            bytes
        }
        _ => {
            return json_error(
                StatusCode::NOT_FOUND,
                format!("cached app icon for virtual display {display_id} is invalid or oversized"),
            );
        }
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "image/png")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(png))
        .unwrap()
}

/// `GET /internal/vd/events` — real-time `text/event-stream` (`event: vd_state\ndata: <json>\n\n`)
/// with immediate initial snapshot and 15s `: keepalive` heartbeats.
async fn handle_vd_events(req: Request<Incoming>, state: DaemonState) -> Response {
    if req.method() != http::Method::GET {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "expected GET");
    }

    // Subscribe BEFORE snapshotting so zero transitions can be missed between connect & snapshot.
    let mut sub = state.subscribe_vd_events();
    let initial_json = state.current_vd_events_json().await;
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);

    tokio::spawn(async move {
        let init_frame = format!("event: vd_state\ndata: {initial_json}\n\n");
        if tx
            .send(Ok(Frame::data(Bytes::from(init_frame))))
            .await
            .is_err()
        {
            return;
        }
        let mut keepalive = tokio::time::interval(SSE_KEEPALIVE_INTERVAL);
        keepalive.tick().await; // consume immediate initial tick
        loop {
            tokio::select! {
                _ = tx.closed() => break,
                _ = keepalive.tick() => {
                    if tx
                        .send(Ok(Frame::data(Bytes::from_static(b": keepalive\n\n"))))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                recv = sub.recv() => {
                    match recv {
                        Ok(_) => {
                            // Broadcast data belongs to the phone. Recompute only the
                            // authorized view before sending an update to an agent.
                            let json = state.current_vd_events_json().await;
                            let frame = format!("event: vd_state\ndata: {json}\n\n");
                            if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                            let fresh = state.current_vd_events_json().await;
                            let frame = format!("event: vd_state\ndata: {fresh}\n\n");
                            if tx.send(Ok(Frame::data(Bytes::from(frame)))).await.is_err() {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    }
                }
            }
        }
    });

    Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "text/event-stream")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::new(ChannelBody { rx }))
        .unwrap()
}

/// Leak-free Drop guard ensuring `vd_stream_stop(display_id)` runs whenever the owning stream exits
/// (client disconnect, cancellation, error, or panic), WITHOUT stopping a newer replacement stream.
struct VdStreamDropGuard {
    state: DaemonState,
    display_id: u32,
    stream_id: u64,
}

impl Drop for VdStreamDropGuard {
    fn drop(&mut self) {
        if self
            .state
            .clear_vd_stream_if_current(self.display_id, self.stream_id)
        {
            #[cfg(test)]
            {
                if let Some(ref mut log) = *self.state.test_stream_stop_log.lock() {
                    log.push(self.display_id);
                }
            }
            let android = self.state.android.clone();
            let display_id = self.display_id;
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    if let Err(e) = android.vd_stream_stop(display_id).await {
                        tracing::debug!(display_id, error = %e, "vd_stream_stop on stream drop");
                    }
                });
            }
        }
    }
}

/// Read and validate one framed `PMV1` packet (`20B header || payload`, enforcing `payload_len <= 4 MiB`).
pub async fn read_pmv1_packet<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<Option<(Bytes, u32, u32)>> {
    let mut hdr = [0u8; PMV1_PACKET_HEADER_LEN];
    match reader.read_exact(&mut hdr).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let flags = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]);
    let width = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
    let payload_len = u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]) as usize;
    if payload_len > PMV1_MAX_PAYLOAD_LEN {
        bail!("PMV1_FRAME_TOO_LARGE: payload_len={payload_len} exceeds cap {PMV1_MAX_PAYLOAD_LEN}");
    }
    let mut packet = vec![0u8; PMV1_PACKET_HEADER_LEN + payload_len];
    packet[..PMV1_PACKET_HEADER_LEN].copy_from_slice(&hdr);
    if payload_len > 0 {
        reader
            .read_exact(&mut packet[PMV1_PACKET_HEADER_LEN..])
            .await?;
    }
    let updated_width = if (flags & PMV1_FLAG_DIMENSION_CHANGE) != 0 && payload_len >= 8 {
        u32::from_be_bytes([
            packet[PMV1_PACKET_HEADER_LEN],
            packet[PMV1_PACKET_HEADER_LEN + 1],
            packet[PMV1_PACKET_HEADER_LEN + 2],
            packet[PMV1_PACKET_HEADER_LEN + 3],
        ])
    } else {
        width
    };
    Ok(Some((Bytes::from(packet), flags, updated_width)))
}

/// Connect to `ShellHelper`'s single-accept stream socket:
/// - `@<name>` -> Linux/Android abstract-namespace Unix socket (avoids Android 17 `u:r:shell:s0` `/data/local/tmp` `sock_file` SELinux denial and leaves zero files on crash)
/// - `<path>` -> standard filesystem Unix socket (used for host/macOS tests)
async fn connect_vd_stream_socket(socket_path: &str) -> Result<UnixStream> {
    if let Some(abstract_name) = socket_path.strip_prefix('@') {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            use std::os::linux::net::SocketAddrExt;
            let name = abstract_name.to_string();
            let std_stream = tokio::task::spawn_blocking(
                move || -> std::io::Result<std::os::unix::net::UnixStream> {
                    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
                    let stream = std::os::unix::net::UnixStream::connect_addr(&addr)?;
                    stream.set_nonblocking(true)?;
                    Ok(stream)
                },
            )
            .await
            .map_err(|e| anyhow::anyhow!("join abstract UDS connect task: {e}"))??;
            return Ok(UnixStream::from_std(std_stream)?);
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            let _ = abstract_name;
            bail!("abstract unix sockets are only supported on Linux/Android");
        }
    }
    Ok(UnixStream::connect(socket_path).await?)
}

/// `GET /internal/vd/{display_id}/stream?codec=h264|hevc&bitrate=6000000&fps=60`
/// Streams raw `PMV1` packets over CNSA 2.0 PQC mTLS HTTP/2 with single-stream ownership,
/// per-packet `<= 4 MiB` cap, live Layer 1/2 sensitive-context shielding, and leak-free encoder stop.
async fn handle_vd_stream(
    req: Request<Incoming>,
    state: DaemonState,
    display_id: u32,
    viewer: Option<ConnectionPermit>,
) -> Response {
    if req.method() != http::Method::GET {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "expected GET");
    }
    let params = match parse_stream_query(req.uri().query()) {
        Ok(p) => p,
        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
    };

    if state.kill_switch().act_paused {
        return json_error(
            StatusCode::FORBIDDEN,
            "ACT_PAUSED_BY_USER: actuation is paused via kill-switch",
        );
    }
    let Some(before) = state.active_vd(display_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            state.format_inactive_vd_error(display_id),
        );
    };
    if let Some(help) = &before.input.help
        && !help.may_stream(viewer.as_ref(), &before)
    {
        let mut response = json_error(StatusCode::FORBIDDEN, "OWNER_ASSISTANCE");
        if let Some(code) = viewer.as_ref().and_then(|v| help.viewer_check(v, &before))
            && let Ok(value) = http::HeaderValue::from_str(code)
        {
            response.headers_mut().insert("x-prism-viewer-check", value);
            response.headers_mut().insert(
                http::header::CACHE_CONTROL,
                http::HeaderValue::from_static("no-store"),
            );
        }
        return response;
    }
    if let Err(e) = check_internal_vd_gate(&state, display_id, None, viewer.as_ref()).await {
        state.clear_vd_gate_cache(Some(display_id));
        return json_error(StatusCode::FORBIDDEN, e.to_string());
    }
    state.touch_vd(display_id);

    let token = match random_bytes::<32>() {
        Ok(t) => t,
        Err(e) => return json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let token_hex = hex_encode(token.as_ref());

    // Claim single-active-stream slot for this display_id (cancelling any prior viewer cleanly).
    let (stream_id, stream_cancel, stop_reason) = {
        let _layout = state.read_layout(display_id).await;
        // Recheck after asynchronous window inspection under the same layout
        // lock used by owner decisions. Never move a stream across a handoff.
        if !state.active_vd(display_id).is_some_and(|vd| {
            vd.created_seq == before.created_seq
                && vd.app_epoch == before.app_epoch
                && vd.input.layout_id == before.input.layout_id
                && match (&vd.input.help, &before.input.help) {
                    (None, None) => true,
                    (Some(h), Some(old)) => {
                        Arc::ptr_eq(h, old) && h.may_stream(viewer.as_ref(), &vd)
                    }
                    _ => false,
                }
        }) {
            return json_error(StatusCode::FORBIDDEN, "OWNER_ASSISTANCE");
        }
        state.register_vd_stream(display_id)
    };
    let drop_guard = VdStreamDropGuard {
        state: state.clone(),
        display_id,
        stream_id,
    };

    #[cfg(test)]
    let mock_pipe = state
        .test_stream_pipes
        .lock()
        .as_mut()
        .and_then(|m| m.get_mut(&display_id).and_then(|q| q.pop_front()));

    #[cfg(test)]
    if let Some((pipe, stream_info)) = mock_pipe {
        return finish_vd_stream_handshake()
            .stream(pipe)
            .stream_info(stream_info)
            .token(token.as_ref())
            .state(state)
            .display_id(display_id)
            .stream_id(stream_id)
            .stream_cancel(stream_cancel)
            .stop_reason(stop_reason)
            .drop_guard(drop_guard)
            .maybe_viewer(viewer)
            .view_only(before.input.help.is_some())
            .gate_recheck_interval(STREAM_GATE_RECHECK_INTERVAL)
            .call()
            .await;
    }

    let stream_info = match state
        .android
        .vd_stream_start(
            display_id,
            &params.codec,
            params.bitrate,
            params.fps,
            &token_hex,
        )
        .await
    {
        Ok(info) => info,
        Err(e) => {
            drop(drop_guard);
            return json_error(StatusCode::BAD_GATEWAY, e.to_string());
        }
    };

    let uds = match tokio::time::timeout(
        Duration::from_secs(5),
        connect_vd_stream_socket(&stream_info.socket_path),
    )
    .await
    {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            drop(drop_guard);
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("connect stream UDS '{}': {e}", stream_info.socket_path),
            );
        }
        Err(_) => {
            drop(drop_guard);
            return json_error(StatusCode::BAD_GATEWAY, "stream UDS connect timeout");
        }
    };

    finish_vd_stream_handshake()
        .stream(uds)
        .stream_info(stream_info)
        .token(token.as_ref())
        .state(state)
        .display_id(display_id)
        .stream_id(stream_id)
        .stream_cancel(stream_cancel)
        .stop_reason(stop_reason)
        .drop_guard(drop_guard)
        .maybe_viewer(viewer)
        .view_only(before.input.help.is_some())
        .gate_recheck_interval(STREAM_GATE_RECHECK_INTERVAL)
        .call()
        .await
}

#[bon::builder]
async fn finish_vd_stream_handshake<S>(
    mut stream: S,
    stream_info: crate::android::ShellVdStreamInfo,
    token: &[u8],
    state: DaemonState,
    display_id: u32,
    stream_id: u64,
    stream_cancel: tokio_util::sync::CancellationToken,
    stop_reason: Arc<SyncMutex<Option<StreamStopReason>>>,
    drop_guard: VdStreamDropGuard,
    gate_recheck_interval: Duration,
    viewer: Option<ConnectionPermit>,
    #[builder(default)] view_only: bool,
) -> Response
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    // Write raw 32-byte authentication token to ShellHelper's single-accept UDS immediately
    if let Err(e) = async {
        stream.write_all(token).await?;
        stream.flush().await?;
        Ok::<(), std::io::Error>(())
    }
    .await
    {
        drop(drop_guard);
        return json_error(
            StatusCode::BAD_GATEWAY,
            format!("stream UDS token handshake failed: {e}"),
        );
    }

    // Read & validate 16-byte PMV1 stream header before sending 200 OK
    let mut header_buf = [0u8; PMV1_HEADER_LEN];
    match tokio::time::timeout(Duration::from_secs(5), stream.read_exact(&mut header_buf)).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            drop(drop_guard);
            return json_error(
                StatusCode::BAD_GATEWAY,
                format!("failed reading PMV1 stream header: {e}"),
            );
        }
        Err(_) => {
            drop(drop_guard);
            return json_error(StatusCode::BAD_GATEWAY, "PMV1 stream header timeout");
        }
    }
    if &header_buf[0..4] != PMV1_MAGIC {
        drop(drop_guard);
        return json_error(
            StatusCode::BAD_GATEWAY,
            "invalid PMV1 stream header magic from ShellHelper",
        );
    }
    let initial_width =
        u32::from_be_bytes([header_buf[8], header_buf[9], header_buf[10], header_buf[11]]);
    tracing::debug!(
        display_id,
        codec = %stream_info.codec,
        width = stream_info.width,
        height = stream_info.height,
        header_width = initial_width,
        "started PMV1 video stream forwarding"
    );

    if let Some(c) = &viewer {
        state.attach_viewer(display_id, stream_id, c);
    }
    let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, std::io::Error>>(32);
    let task_state = state.clone();
    tokio::spawn(async move {
        let _guard = drop_guard;
        // Linked watcher runs periodic Layer 1/2 FLAG_SECURE gate checks + touch_vd OUT-OF-BAND
        // so read_pmv1_packet(&mut stream) is NEVER cancelled mid-packet (100% cancel-safe, 0 stutter).
        let watcher_cancel = stream_cancel.child_token();
        let _watcher_drop = watcher_cancel.clone().drop_guard();
        {
            let watcher_state = task_state.clone();
            let watcher_token = watcher_cancel;
            tokio::spawn(async move {
                let mut gate_tick = tokio::time::interval(gate_recheck_interval);
                gate_tick.tick().await; // skip immediate tick (pre-flight already ran)
                loop {
                    tokio::select! {
                        _ = watcher_token.cancelled() => break,
                        _ = gate_tick.tick() => {
                            if let Err(e) = check_internal_vd_gate(&watcher_state, display_id, Some(stream_id), viewer.as_ref()).await {
                                tracing::info!(
                                    display_id,
                                    reason = %e,
                                    "pausing/closing PMV1 stream due to sensitive context or pause"
                                );
                                watcher_state.clear_vd_gate_cache(Some(display_id));
                                watcher_state.cancel_vd_stream_if_current(
                                    display_id,
                                    stream_id,
                                    StreamStopReason::SensitiveOrPaused,
                                );
                                break;
                            }
                            watcher_state.touch_vd(display_id);
                        }
                    }
                }
            });
        }

        if tx
            .send(Ok(Frame::data(Bytes::copy_from_slice(&header_buf))))
            .await
            .is_err()
        {
            return;
        }
        let mut current_width = initial_width;

        // Every competing select! arm (tx.closed / stream_cancel) breaks and drops `stream`,
        // so read_pmv1_packet(&mut stream) is never cancelled and re-entered on the same socket.
        loop {
            tokio::select! {
                biased;
                _ = tx.closed() => break,
                _ = stream_cancel.cancelled() => {
                    let reason = *stop_reason.lock();
                    match reason {
                        Some(StreamStopReason::SensitiveOrPaused) => {
                            let pkt = encode_pmv1_paused_sensitive_packet(current_width);
                            let _ = tx.send(Ok(Frame::data(Bytes::copy_from_slice(&pkt)))).await;
                        }
                        Some(StreamStopReason::Replaced | StreamStopReason::VdDestroyed) | None => {
                            if task_state.kill_switch().act_paused {
                                let pkt = encode_pmv1_paused_sensitive_packet(current_width);
                                let _ = tx.send(Ok(Frame::data(Bytes::copy_from_slice(&pkt)))).await;
                            }
                        }
                    }
                    break;
                }
                pkt_res = read_pmv1_packet(&mut stream) => {
                    match pkt_res {
                        Ok(Some((bytes, _flags, w))) => {
                            if w > 0 {
                                current_width = w;
                            }
                            if tx.send(Ok(Frame::data(bytes))).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(e) => {
                            tracing::warn!(display_id, error = %e, "PMV1 stream terminated");
                            break;
                        }
                    }
                }
            }
        }
    });

    let mut response = Response::builder();
    if view_only {
        response = response.header("x-prism-view-only", "1");
    }
    response
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/octet-stream")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::new(ChannelBody { rx }))
        .unwrap()
}

#[derive(Debug, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum InternalVdInputReq {
    Touch {
        phase: VdTouchAction,
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        keycode: u32,
    },
    CommitText {
        text: String,
    },
    Destroy,
    Relaunch,
}

/// Validate and clamp a pointer coordinate against VirtualDisplay `(width, height)`.
pub fn validate_and_clamp_vd_xy(x: f32, y: f32, width: u32, height: u32) -> Result<(f32, f32)> {
    if !x.is_finite() || !y.is_finite() {
        bail!("touch/scroll coordinates must be finite");
    }
    let max_x = width as f32;
    let max_y = height as f32;
    if x < 0.0 || y < 0.0 || x > max_x || y > max_y {
        bail!("coordinates ({x:.1}, {y:.1}) out of bounds for VirtualDisplay ({width}x{height})");
    }
    Ok((
        x.clamp(0.0, width.saturating_sub(1) as f32),
        y.clamp(0.0, height.saturating_sub(1) as f32),
    ))
}

/// `POST /internal/vd/{display_id}/input` — low-latency human input & per-VD controls for `phone-mcp-view`.
/// - Only the phone can change the human lock. Destroy affects an owned, unlocked display.
/// - `touch` / `scroll` / `key` / `commit_text`: enforces `!act_paused` + Layer 1/2 sensitive-app/FLAG_SECURE gate,
///   strictly allowlists keycodes, and calls `state.record_desktop_input(display_id)` (5s `HUMAN_ACTIVE_YIELD` + snapshot invalidation).
async fn handle_vd_input(
    req: Request<Incoming>,
    state: DaemonState,
    display_id: u32,
    connection: crate::state::approval::ConnectionPermit,
) -> Response {
    if req.method() != http::Method::POST {
        return json_error(StatusCode::METHOD_NOT_ALLOWED, "expected POST");
    }

    if let Some(cl) = req
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.parse::<usize>().ok())
        && cl > INTERNAL_INPUT_MAX_BODY_BYTES
    {
        return json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "request body exceeds 64 KiB limit",
        );
    }

    let body_bytes = match Limited::new(req.into_body(), INTERNAL_INPUT_MAX_BODY_BYTES)
        .collect()
        .await
    {
        Ok(c) => c.to_bytes(),
        Err(_) => {
            return json_error(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeded 64 KiB limit or read error",
            );
        }
    };

    let Some(vd) = state.active_vd(display_id) else {
        return json_error(
            StatusCode::NOT_FOUND,
            state.format_inactive_vd_error(display_id),
        );
    };

    let cmd: InternalVdInputReq = match serde_json::from_slice(&body_bytes) {
        Ok(c) => c,
        Err(e) => {
            return json_error(
                StatusCode::BAD_REQUEST,
                format!("invalid /internal/vd/{display_id}/input payload: {e}"),
            );
        }
    };
    if vd.input.help.is_some() {
        return json_error(StatusCode::FORBIDDEN, "OWNER_ASSISTANCE");
    }

    if matches!(cmd, InternalVdInputReq::Key { keycode: 3 }) {
        return json_error(StatusCode::FORBIDDEN, "PHONE_OWNER_REQUIRED");
    }
    if vd.human_locked {
        return json_error(StatusCode::FORBIDDEN, "VD_HUMAN_LOCKED");
    }
    use phone_mcp_core::permissions::Action as Cap;
    let actions: &[Cap] = match &cmd {
        InternalVdInputReq::Destroy => &[Cap::Destroy],
        InternalVdInputReq::Relaunch => &[Cap::Launch],
        InternalVdInputReq::Touch { .. } => &[Cap::Tap, Cap::Swipe],
        InternalVdInputReq::Scroll { .. } => &[Cap::Swipe],
        InternalVdInputReq::Key { keycode: 66 } => &[Cap::Key, Cap::Submit],
        InternalVdInputReq::Key { .. } => &[Cap::Key],
        InternalVdInputReq::CommitText { .. } => &[Cap::Text],
    };
    let change = if matches!(
        cmd,
        InternalVdInputReq::Destroy | InternalVdInputReq::Relaunch
    ) {
        let Ok(change) = vd.prepare_change() else {
            return json_error(StatusCode::CONFLICT, "INPUT_BUSY");
        };
        Some(change)
    } else {
        None
    };
    let Ok(commit) = connection.commit(&state) else {
        return json_error(StatusCode::FORBIDDEN, "ACT_PAUSED_BY_USER");
    };
    if connection
        .viewer(
            &state,
            vd.foreground_pkg.as_deref(),
            actions,
            matches!(
                cmd,
                InternalVdInputReq::Touch {
                    phase: VdTouchAction::Move | VdTouchAction::Up | VdTouchAction::Cancel,
                    ..
                }
            ),
            &commit,
        )
        .await
        .is_err()
    {
        return json_error(StatusCode::FORBIDDEN, "VIEWER_ACTION_DENIED");
    }
    if !state
        .active_vd(display_id)
        .is_some_and(|current| !current.human_locked && current.check_viewer_target(&vd).is_ok())
    {
        return json_error(StatusCode::CONFLICT, "DISPLAY_CHANGED");
    }
    match (cmd, change) {
        (InternalVdInputReq::Destroy, Some(change)) => {
            match state
                .destroy_authorized(change, VdCloseReason::DismissedByUser, &commit)
                .await
            {
                Ok((destroyed, _)) => json_ok(serde_json::json!({
                    "ok": true,
                    "display_id": display_id,
                    "destroyed": destroyed,
                })),
                Err(e)
                    if matches!(
                        e.to_string().as_str(),
                        "OWNER_ASSISTANCE" | "DISPLAY_CHANGED" | "INPUT_BUSY"
                    ) =>
                {
                    json_error(StatusCode::CONFLICT, e.to_string())
                }
                Err(e) => json_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            }
        }
        (InternalVdInputReq::Relaunch, Some(change)) => match state
            .relaunch_authorized(display_id, Some(change), Some(&commit))
            .await
        {
            Ok(pkg) => {
                let _ = state.record_desktop_input(display_id);
                json_ok(serde_json::json!({
                    "ok": true,
                    "display_id": display_id,
                    "package": pkg,
                    "human_yield_remaining_ms": HUMAN_YIELD_DURATION_MS,
                }))
            }
            Err(e) => {
                let msg = e.to_string();
                let status = if msg.contains("ACT_PAUSED_BY_USER")
                    || msg.contains("BLOCKED_SENSITIVE_CONTEXT")
                    || msg.contains("LOCKSCREEN_VD_DISABLED")
                    || msg.contains("FOREGROUND_CONFLICT")
                    || msg.contains("VD_APP_CONFLICT")
                {
                    StatusCode::FORBIDDEN
                } else if msg.contains("DISPLAY_CHANGED")
                    || msg.contains("OWNER_ASSISTANCE")
                    || msg == "INPUT_BUSY"
                {
                    StatusCode::CONFLICT
                } else if msg.contains("NO_PREVIOUS_APP")
                    || msg.contains("INVALID_DISPLAY_ID")
                    || msg.starts_with("VD_")
                {
                    StatusCode::NOT_FOUND
                } else {
                    StatusCode::BAD_GATEWAY
                };
                json_error(status, msg)
            }
        },
        (interactive, _) => {
            if state.kill_switch().act_paused {
                return json_error(
                    StatusCode::FORBIDDEN,
                    "ACT_PAUSED_BY_USER: actuation is paused via kill-switch",
                );
            }
            // Fast path for ALL interactive actions when the linked 600ms stream gate watcher
            // (or a prior input within 1500ms) already verified Layer 2 FLAG_SECURE:
            // always checks live act_paused + tracked foreground_pkg Layer 1 deny-list synchronously,
            // falling back to live dumpsys check_internal_vd_gate ONLY when cache is cold/invalidated.
            if !state.has_app_limits() && state.is_recent_vd_gate_ok(display_id) {
                if let Some(ref fg) = vd.foreground_pkg
                    && safety::is_hard_denied_package(fg)
                {
                    state.clear_vd_gate_cache(Some(display_id));
                    return json_error(
                        StatusCode::FORBIDDEN,
                        format!(
                            "BLOCKED_SENSITIVE_CONTEXT: sensitive foreground '{fg}' on display {display_id}"
                        ),
                    );
                }
            } else {
                if let Err(e) = check_internal_vd_gate(&state, display_id, None, None).await {
                    state.clear_vd_gate_cache(Some(display_id));
                    return json_error(StatusCode::FORBIDDEN, e.to_string());
                }
            }

            // Validate parameters BEFORE recording human yield so malformed inputs never trigger yield.
            let validated = match interactive {
                InternalVdInputReq::Touch { phase, x, y } => {
                    let (cx, cy) = match validate_and_clamp_vd_xy(x, y, vd.width, vd.height) {
                        Ok(v) => v,
                        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
                    };
                    ValidatedInput::Touch {
                        phase,
                        x: cx,
                        y: cy,
                    }
                }
                InternalVdInputReq::Scroll { x, y, dx, dy } => {
                    if !dx.is_finite() || !dy.is_finite() {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            "scroll deltas dx/dy must be finite",
                        );
                    }
                    let (cx, cy) = match validate_and_clamp_vd_xy(x, y, vd.width, vd.height) {
                        Ok(v) => v,
                        Err(e) => return json_error(StatusCode::BAD_REQUEST, e.to_string()),
                    };
                    ValidatedInput::Scroll {
                        x: cx,
                        y: cy,
                        dx: dx.clamp(-50.0, 50.0),
                        dy: dy.clamp(-50.0, 50.0),
                    }
                }
                InternalVdInputReq::Key { keycode } => {
                    if !INTERNAL_VD_ALLOWED_KEYCODES.contains(&keycode) {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "KEYCODE_NOT_ALLOWED: keycode {keycode} is not in the internal VD allowlist"
                            ),
                        );
                    }
                    ValidatedInput::Key { keycode }
                }
                InternalVdInputReq::CommitText { text } => {
                    if text.is_empty() || text.len() > INTERNAL_COMMIT_TEXT_MAX_BYTES {
                        return json_error(
                            StatusCode::BAD_REQUEST,
                            format!(
                                "commit_text requires 1..={INTERNAL_COMMIT_TEXT_MAX_BYTES} UTF-8 bytes"
                            ),
                        );
                    }
                    ValidatedInput::CommitText { text }
                }
                InternalVdInputReq::Destroy | InternalVdInputReq::Relaunch => unreachable!(),
            };

            let Ok(turn) = state.human_turn(&vd).await else {
                return json_error(StatusCode::CONFLICT, "DISPLAY_CHANGED");
            };
            if commit.run(|| connection.check(&state)).is_err() {
                return json_error(StatusCode::FORBIDDEN, "ACTUATION_UNAVAILABLE");
            }
            // Trigger 5s HUMAN_ACTIVE_YIELD & invalidate stale SnapshotCache for this display_id!
            let newly_yielding = match state.record_desktop_input(display_id) {
                Ok(n) => n,
                Err(e) => return json_error(StatusCode::NOT_FOUND, e.to_string()),
            };

            let handled_by_test = {
                #[cfg(test)]
                {
                    let mut guard = state.test_vd_input_log.lock();
                    if let Some(ref mut log) = *guard {
                        let tag = match &validated {
                            ValidatedInput::Touch { phase, x, y } => {
                                format!("touch:{phase:?}:{x:.1},{y:.1}")
                            }
                            ValidatedInput::Scroll { x, y, dx, dy } => {
                                format!("scroll:{x:.1},{y:.1}:{dx:.1},{dy:.1}")
                            }
                            ValidatedInput::Key { keycode } => format!("key:{keycode}"),
                            ValidatedInput::CommitText { text } => {
                                format!("commit_text:len={}", text.len())
                            }
                        };
                        log.push((display_id, tag));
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

            let is_back_key = matches!(validated, ValidatedInput::Key { keycode: 4 });
            let back_epoch = is_back_key
                .then(|| state.vd_app_epoch(display_id))
                .flatten();
            if !handled_by_test {
                let exec_res = match validated {
                    ValidatedInput::Touch { phase, x, y } => {
                        state.android.inject_touch(display_id, phase, x, y).await
                    }
                    ValidatedInput::Scroll { x, y, dx, dy } => {
                        state
                            .android
                            .inject_vd_scroll(display_id, x, y, dx, dy)
                            .await
                    }
                    ValidatedInput::Key { keycode } => {
                        state.android.inject_key(display_id, keycode as i32).await
                    }
                    ValidatedInput::CommitText { text } => state
                        .android
                        .input_text_unified(display_id, &text, false)
                        .await
                        .map(|_| ()),
                };
                if let Err(e) = exec_res {
                    let msg = e.to_string();
                    let status = if msg.contains("DEVICE_LOCKED")
                        || msg.contains("LOCKSCREEN_VD_DISABLED")
                        || msg.contains("BLOCKED_SENSITIVE_CONTEXT")
                    {
                        StatusCode::FORBIDDEN
                    } else {
                        StatusCode::BAD_GATEWAY
                    };
                    return json_error(status, msg);
                }

                // Non-blocking 350ms post-Back probe catches apps using moveTaskToBack (where
                // TaskStackListener.onTaskRemoved doesn't fire), guarded by `back_epoch` so any
                // newer relaunch/launch/VdAppReady turns a stale timer into a guaranteed no-op!
                if let Some(expected_epoch) = back_epoch {
                    let st = state.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(350)).await;
                        if !st.is_active_vd(display_id) {
                            return;
                        }
                        let fg_map = gate::probe_foreground_pkgs_for_displays(&[display_id]).await;
                        if !fg_map.contains_key(&display_id)
                            && st.mark_vd_app_exited_if_epoch(display_id, expected_epoch)
                        {
                            tracing::info!(
                                display_id,
                                "VD foreground empty 350ms after KEYCODE_BACK; marked app_exited=true"
                            );
                            let _ = st.write_health_file().await;
                            st.notify_vd_state_changed().await;
                        }
                    });
                }
            }

            drop(turn);
            if newly_yielding {
                let st = state.clone();
                tokio::spawn(async move {
                    st.notify_vd_state_changed().await;
                });
            }
            json_ok(serde_json::json!({
                "ok": true,
                "display_id": display_id,
                "human_yield_remaining_ms": HUMAN_YIELD_DURATION_MS,
            }))
        }
    }
}

enum ValidatedInput {
    Touch {
        phase: VdTouchAction,
        x: f32,
        y: f32,
    },
    Scroll {
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        keycode: u32,
    },
    CommitText {
        text: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_internal_vd_routes_and_preserves_404_on_legacy_frame() {
        assert_eq!(
            parse_internal_vd_route("/internal/vd/events"),
            Some(InternalVdRoute::Events)
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/84/stream"),
            Some(InternalVdRoute::Stream(84))
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/84/input"),
            Some(InternalVdRoute::Input(84))
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/84/icon"),
            Some(InternalVdRoute::Icon(84))
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/0/stream"),
            Some(InternalVdRoute::InvalidDisplayId)
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/0/icon"),
            Some(InternalVdRoute::InvalidDisplayId)
        );
        assert_eq!(
            parse_internal_vd_route("/internal/vd/abc/input"),
            Some(InternalVdRoute::InvalidDisplayId)
        );
        // Legacy frame endpoints MUST remain None (-> 404)
        assert_eq!(parse_internal_vd_route("/internal/vd/active/frame"), None);
        assert_eq!(parse_internal_vd_route("/internal/vd/3/frame"), None);
        assert_eq!(parse_internal_vd_route("/internal/vd/pause"), None);
    }

    #[test]
    fn parses_and_clamps_stream_query_params_and_validates_xy() {
        let def = parse_stream_query(None).unwrap();
        assert_eq!(
            def,
            StreamQueryParams {
                codec: "h264".into(),
                bitrate: 6_000_000,
                fps: 60,
            }
        );

        let hevc = parse_stream_query(Some("codec=HEVC&bitrate=99999999&fps=120")).unwrap();
        assert_eq!(
            hevc,
            StreamQueryParams {
                codec: "hevc".into(),
                bitrate: 20_000_000,
                fps: 60,
            }
        );

        let low = parse_stream_query(Some("codec=h264&bitrate=100&fps=1")).unwrap();
        assert_eq!(low.bitrate, 500_000);
        assert_eq!(low.fps, 10);

        assert!(parse_stream_query(Some("codec=vp9")).is_err());
        assert!(parse_stream_query(Some("bitrate=abc")).is_err());

        assert_eq!(
            validate_and_clamp_vd_xy(1080.0, 2340.0, 1080, 2340).unwrap(),
            (1079.0, 2339.0)
        );
        assert!(validate_and_clamp_vd_xy(-1.0, 10.0, 1080, 2340).is_err());
        assert!(validate_and_clamp_vd_xy(f32::NAN, 10.0, 1080, 2340).is_err());
        assert!(validate_and_clamp_vd_xy(2000.0, 10.0, 1080, 2340).is_err());
    }

    #[tokio::test]
    async fn pmv1_packet_reader_enforces_4mib_cap_and_paused_sensitive_encoding() {
        let paused = encode_pmv1_paused_sensitive_packet(1080);
        assert_eq!(paused.len(), PMV1_PACKET_HEADER_LEN);
        assert_eq!(u64::from_be_bytes(paused[0..8].try_into().unwrap()), 0);
        assert_eq!(
            u32::from_be_bytes(paused[8..12].try_into().unwrap()),
            PMV1_FLAG_PAUSED_SENSITIVE
        );
        assert_eq!(u32::from_be_bytes(paused[12..16].try_into().unwrap()), 1080);
        assert_eq!(u32::from_be_bytes(paused[16..20].try_into().unwrap()), 0);

        // Oversized payload_len (> 4 MiB) MUST fail closed!
        let mut bad = [0u8; PMV1_PACKET_HEADER_LEN];
        let too_big = (PMV1_MAX_PAYLOAD_LEN as u32) + 1;
        bad[16..20].copy_from_slice(&too_big.to_be_bytes());
        let mut slice: &[u8] = &bad;
        let err = read_pmv1_packet(&mut slice).await.unwrap_err().to_string();
        assert!(err.contains("PMV1_FRAME_TOO_LARGE"), "got: {err}");

        // Valid DIMENSION_CHANGE packet updates width cleanly
        let mut dim_pkt = Vec::with_capacity(PMV1_PACKET_HEADER_LEN + 8);
        dim_pkt.extend_from_slice(&12345u64.to_be_bytes());
        dim_pkt.extend_from_slice(&PMV1_FLAG_DIMENSION_CHANGE.to_be_bytes());
        dim_pkt.extend_from_slice(&720u32.to_be_bytes());
        dim_pkt.extend_from_slice(&8u32.to_be_bytes());
        dim_pkt.extend_from_slice(&720u32.to_be_bytes());
        dim_pkt.extend_from_slice(&1560u32.to_be_bytes());
        let mut slice2: &[u8] = &dim_pkt;
        let (pkt_bytes, flags, updated_w) = read_pmv1_packet(&mut slice2).await.unwrap().unwrap();
        assert_eq!(pkt_bytes.len(), PMV1_PACKET_HEADER_LEN + 8);
        assert_eq!(flags, PMV1_FLAG_DIMENSION_CHANGE);
        assert_eq!(updated_w, 720);
    }

    #[tokio::test]
    async fn split_chunk_pmv1_packet_survives_multiple_gate_ticks_and_watcher_pauses_on_flag_secure()
     {
        use phone_mcp_core::config::{DaemonConfig, ModePaths};
        use phone_mcp_core::types::{KillSwitch, RuntimeMode};
        use std::collections::HashMap;
        use zeroize::Zeroizing;

        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x42u8; 32]),
            vec![],
        )
        .unwrap();
        *state.test_stream_stop_log.lock() = Some(Vec::new());
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        let wgen = state.android.worker_generation();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 84,
                name: "split_test".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: true,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: crate::state::now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        let make_win = |flag_secure: bool| crate::gate::DeviceWindowState {
            display_id: 84,
            screen_on: false,
            locked: true,
            ce_unlocked: true,
            foreground_pkg: "com.android.settings".into(),
            foreground_activity: "com.android.settings/.Settings".into(),
            visible_windows: vec![crate::gate::VisibleWindow {
                display_id: 84,
                title: "com.android.settings/.Settings".into(),
                package: "com.android.settings".into(),
                is_on_screen: true,
                flag_secure,
            }],
            flag_secure,
        };
        let mut win_map = HashMap::new();
        win_map.insert(84, make_win(false));
        *state.test_window_states.lock() = Some(win_map);

        let (daemon_pipe, mut enc_pipe) = tokio::io::duplex(64 * 1024);
        let expected_payload: Vec<u8> = (0u8..64u8).map(|i| i.wrapping_mul(3) ^ 0xA5).collect();
        let mut full_pkt = Vec::with_capacity(PMV1_PACKET_HEADER_LEN + expected_payload.len());
        full_pkt.extend_from_slice(&99_000u64.to_be_bytes());
        full_pkt.extend_from_slice(&0x02u32.to_be_bytes()); // KEYFRAME
        full_pkt.extend_from_slice(&1080u32.to_be_bytes());
        full_pkt.extend_from_slice(&(expected_payload.len() as u32).to_be_bytes());
        full_pkt.extend_from_slice(&expected_payload);

        let pkt_for_enc = full_pkt.clone();
        let enc_task = tokio::spawn(async move {
            let mut tok = [0u8; 32];
            enc_pipe.read_exact(&mut tok).await.unwrap();

            let mut hdr = [0u8; PMV1_HEADER_LEN];
            hdr[0..4].copy_from_slice(PMV1_MAGIC);
            hdr[4] = 1;
            hdr[5] = 1;
            hdr[8..12].copy_from_slice(&1080u32.to_be_bytes());
            hdr[12..16].copy_from_slice(&2340u32.to_be_bytes());
            enc_pipe.write_all(&hdr).await.unwrap();
            enc_pipe.flush().await.unwrap();

            // Deliberately split packet across MULTIPLE 20ms gate-check ticks:
            // 1) first 10 bytes of 20B packet header, pause 75ms (~3 gate ticks)
            enc_pipe.write_all(&pkt_for_enc[..10]).await.unwrap();
            enc_pipe.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(75)).await;

            // 2) remaining 10B header + first 20B payload, pause 75ms (~3 more gate ticks)
            enc_pipe.write_all(&pkt_for_enc[10..40]).await.unwrap();
            enc_pipe.flush().await.unwrap();
            tokio::time::sleep(Duration::from_millis(75)).await;

            // 3) final 44B payload
            enc_pipe.write_all(&pkt_for_enc[40..]).await.unwrap();
            enc_pipe.flush().await.unwrap();

            // Keep open until daemon watcher cancels on FLAG_SECURE
            let mut drain = [0u8; 16];
            let _ = enc_pipe.read(&mut drain).await;
        });

        let (stream_id, stream_cancel, stop_reason) = state.register_vd_stream(84);
        let drop_guard = VdStreamDropGuard {
            state: state.clone(),
            display_id: 84,
            stream_id,
        };
        let token = [0x5Au8; 32];
        let info = crate::android::ShellVdStreamInfo {
            socket_path: "/data/local/tmp/pmcp_stream_test_1.sock".into(),
            codec: "h264".into(),
            width: 1080,
            height: 2340,
        };
        let resp = finish_vd_stream_handshake()
            .stream(daemon_pipe)
            .stream_info(info)
            .token(&token)
            .state(state.clone())
            .display_id(84)
            .stream_id(stream_id)
            .stream_cancel(stream_cancel)
            .stop_reason(stop_reason)
            .drop_guard(drop_guard)
            .gate_recheck_interval(Duration::from_millis(20))
            .call()
            .await;
        assert_eq!(resp.status(), StatusCode::OK);

        let mut body = resp.into_body();
        let mut received = Vec::new();
        while received.len() < PMV1_HEADER_LEN + full_pkt.len() {
            let f = tokio::time::timeout(Duration::from_secs(3), body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Ok(d) = f.into_data() {
                received.extend_from_slice(&d);
            }
        }
        // Split-chunk packet MUST arrive 100% bit-identical across ~6 gate-check ticks!
        assert_eq!(&received[..4], PMV1_MAGIC);
        assert_eq!(&received[PMV1_HEADER_LEN..], full_pkt.as_slice());

        // Now flip FLAG_SECURE=true -> background watcher must cancel stream & emit 20B FLAG_PAUSED_SENSITIVE!
        state
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .insert(84, make_win(true));
        while let Ok(Some(Ok(f))) = tokio::time::timeout(Duration::from_secs(2), body.frame()).await
        {
            if let Ok(d) = f.into_data() {
                received.extend_from_slice(&d);
            }
        }
        assert_eq!(
            received.len(),
            PMV1_HEADER_LEN + full_pkt.len() + PMV1_PACKET_HEADER_LEN
        );
        let tail = &received[PMV1_HEADER_LEN + full_pkt.len()..];
        assert_eq!(
            u32::from_be_bytes(tail[8..12].try_into().unwrap()),
            PMV1_FLAG_PAUSED_SENSITIVE
        );
        assert_eq!(u32::from_be_bytes(tail[16..20].try_into().unwrap()), 0);

        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*state.test_stream_stop_log.lock(), Some(vec![84]));
        let _ = enc_task.await;
        state.store.shutdown();
    }
}
