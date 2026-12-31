use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use bon::Builder;
use crossbeam_channel as cb;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use parking_lot::Mutex as SyncMutex;
use phone_mcp_core::pqc::{
    ActRequestSigner, HEADER_ACT_NONCE, HEADER_ACT_SIG, HEADER_ACT_TS, build_act_transcript,
    build_client_tls_config, export_client_keying_material, generate_act_nonce, parse_sha384_hex,
    sha384,
};
use phone_mcp_core::types::{VdHandoff, VirtualDisplayInfo};
use rustls::pki_types::ServerName;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc, watch};
use tokio_rustls::TlsConnector;
use tracing::{info, warn};
use zeroize::Zeroizing;

use crate::decoder::{
    DecodedFrame, PMV1_FLAG_DIMENSION_CHANGE, PMV1_FLAG_PAUSED_SENSITIVE, Pmv1Event,
    Pmv1StreamReader, VideoDecoder, parse_dimension_change_payload,
};
#[cfg(target_os = "linux")]
use phone_mcp_core::desktop::link::{GatewayTarget, LinkIssue, LinkPath, LinkPhase, ViewerReport};

#[derive(Clone, Builder)]
pub struct ViewerClientConfig {
    pub target_addr: String,
    #[cfg(target_os = "linux")]
    pub gateway: Option<watch::Receiver<GatewayTarget>>,
    pub server_name: String,
    pub server_cert_sha384: String,
    pub ca_cert_path: PathBuf,
    pub act_cert_path: PathBuf,
    pub act_key_path: PathBuf,
    pub codec: String,
    pub bitrate: u32,
    pub fps: u32,
}

#[derive(Debug, Clone, Deserialize)]
pub struct VdEventsSnapshot {
    #[serde(default)]
    pub viewer_access: Option<phone_mcp_core::config::DisplayAccess>,
    #[serde(default)]
    pub viewer_destroy: Option<bool>,
    #[serde(default)]
    pub active_displays: Vec<VirtualDisplayInfo>,
    #[serde(default)]
    pub act_paused: bool,
    #[serde(default)]
    pub phone_handoff: Option<VdHandoff>,
    #[serde(default)]
    #[allow(dead_code)]
    pub allow_lockscreen_vd: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub screen_on: bool,
    #[serde(default)]
    #[allow(dead_code)]
    pub locked: bool,
    #[serde(default)]
    pub preview_open_seq: u64,
    #[serde(default)]
    pub preview_focus_display_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnState {
    Connecting,
    Connected,
    WaitingForPhone,
    Rejected(u16),
}

#[derive(Debug, Clone)]
pub enum ViewerEvent {
    ConnectionStatus(ConnState),
    VdState(VdEventsSnapshot),
    AppIcon {
        #[allow(dead_code)]
        display_id: u32,
        icon_sha256: String,
        png_bytes: Vec<u8>,
    },
    StreamDimensions {
        display_id: u32,
        width: u32,
        height: u32,
    },
    StreamEnded(u32),
    StreamAccess {
        display_id: u32,
        blocked: Option<StreamBlock>,
        view_only: bool,
    },
    ControlFailed(ControlAction),
    ReopenFailed(VdHandoff, ControlAction),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlAction {
    Input,
    Close,
    Relaunch,
    PhoneInUse,
    Reopen,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamBlock {
    Checking,
    Locked,
    Assistance,
    VerifyDesktop(u32),
    Sensitive,
    Denied,
}

impl StreamBlock {
    fn with_check(self, check: Option<&HeaderValue>) -> Self {
        if self == Self::Assistance
            && let Some(code) = check.and_then(|h| h.to_str().ok())
            && code.len() == 6
            && code.bytes().all(|b| b.is_ascii_digit())
            && let Ok(number) = code.parse()
        {
            return Self::VerifyDesktop(number);
        }
        self
    }

    pub fn from_forbidden(body: &str) -> Self {
        if body.contains("LOCKSCREEN_VD_DISABLED") {
            Self::Locked
        } else if body.contains("OWNER_ASSISTANCE") {
            Self::Assistance
        } else if body.contains("BLOCKED_SENSITIVE_CONTEXT") || body.contains("FLAG_SECURE") {
            Self::Sensitive
        } else {
            Self::Denied
        }
    }
}

#[derive(Debug, Clone)]
pub enum ViewerCommand {
    BeginControl(u32, Arc<AtomicBool>),
    SelectDisplay(Option<u32>),
    Touch {
        display_id: u32,
        phase: &'static str,
        x: f32,
        y: f32,
    },
    Scroll {
        display_id: u32,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        display_id: u32,
        keycode: u32,
    },
    CommitText {
        display_id: u32,
        text: String,
    },
    DestroyVd {
        display_id: u32,
    },
    RelaunchVd {
        display_id: u32,
    },
    ReopenHandoff(VdHandoff),
    Shutdown,
}

/// Strictly ordered interactive input events routed through a single FIFO worker task so
/// `move` never overtakes `down` or fires after `up`, fast tap `up` never beats `down`, and
/// `Key(ENTER)` never overtakes `CommitText`.
#[derive(Debug, Clone)]
enum InteractiveInput {
    BeginControl(u32, Arc<AtomicBool>),
    Touch {
        display_id: u32,
        phase: &'static str,
        x: f32,
        y: f32,
    },
    Scroll {
        display_id: u32,
        x: f32,
        y: f32,
        dx: f32,
        dy: f32,
    },
    Key {
        display_id: u32,
        keycode: u32,
    },
    CommitText {
        display_id: u32,
        text: String,
    },
}

const TOUCH_MOVE_COALESCE_INTERVAL: Duration = Duration::from_millis(8);

async fn run_ordered_input_worker<F, Fut>(
    mut rx: mpsc::UnboundedReceiver<InteractiveInput>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut dispatch: F,
) where
    F: FnMut(InteractiveInput) -> Fut,
    Fut: std::future::Future<Output = ()>,
{
    let mut pending_move: Option<(u32, f32, f32)> = None;
    let mut move_deadline: Option<tokio::time::Instant> = None;
    let mut last_move_sent = tokio::time::Instant::now() - TOUCH_MOVE_COALESCE_INTERVAL;

    loop {
        let next_ev: Option<InteractiveInput> = if let Some(deadline) = move_deadline {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                ev = rx.recv() => {
                    match ev {
                        Some(e) => Some(e),
                        None => break,
                    }
                }
                _ = tokio::time::sleep_until(deadline) => None,
            }
        } else {
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                    continue;
                }
                ev = rx.recv() => {
                    match ev {
                        Some(e) => Some(e),
                        None => break,
                    }
                }
            }
        };

        // Drain immediately queued events while coalescing consecutive `move` events and
        // preserving exact causal ordering for every non-`move` event.
        let mut to_execute: Option<InteractiveInput> = None;
        if let Some(ev) = next_ev {
            match ev {
                InteractiveInput::Touch {
                    display_id,
                    phase: "move",
                    x,
                    y,
                } => {
                    pending_move = Some((display_id, x, y));
                    while let Ok(more) = rx.try_recv() {
                        match more {
                            InteractiveInput::Touch {
                                display_id: d2,
                                phase: "move",
                                x: x2,
                                y: y2,
                            } => {
                                pending_move = Some((d2, x2, y2));
                            }
                            other => {
                                to_execute = Some(other);
                                break;
                            }
                        }
                    }
                }
                other => {
                    to_execute = Some(other);
                }
            }
        }

        if let Some(ev) = to_execute {
            match &ev {
                InteractiveInput::BeginControl(..) => {
                    pending_move = None;
                    move_deadline = None;
                }
                // Never emit a stale queued `move` immediately before `down`, `up`, or `cancel`!
                InteractiveInput::Touch {
                    phase: "down" | "up" | "cancel",
                    ..
                } => {
                    pending_move = None;
                    move_deadline = None;
                }
                _ => {
                    if let Some((display_id, x, y)) = pending_move.take() {
                        move_deadline = None;
                        dispatch(InteractiveInput::Touch {
                            display_id,
                            phase: "move",
                            x,
                            y,
                        })
                        .await;
                        last_move_sent = tokio::time::Instant::now();
                    }
                }
            }
            dispatch(ev).await;
            continue;
        }

        // Only a coalesced `move` is pending: send if 8ms interval elapsed, otherwise arm deadline.
        if let Some((display_id, x, y)) = pending_move {
            let now = tokio::time::Instant::now();
            if now.saturating_duration_since(last_move_sent) >= TOUCH_MOVE_COALESCE_INTERVAL {
                pending_move = None;
                move_deadline = None;
                dispatch(InteractiveInput::Touch {
                    display_id,
                    phase: "move",
                    x,
                    y,
                })
                .await;
                last_move_sent = tokio::time::Instant::now();
            } else if move_deadline.is_none() {
                move_deadline = Some(last_move_sent + TOUCH_MOVE_COALESCE_INTERVAL);
            }
        }
    }
}

/// Shared latest-frame mailbox: decoding writes the newest frame (dropping any unread stale frame
/// so latency never accumulates), and GPUI takes it on paint.
pub struct FrameMailbox {
    latest: SyncMutex<Option<(u32, DecodedFrame)>>,
    dirty: AtomicBool,
}

impl Default for FrameMailbox {
    fn default() -> Self {
        Self {
            latest: SyncMutex::new(None),
            dirty: AtomicBool::new(false),
        }
    }
}

impl FrameMailbox {
    pub fn store(&self, display_id: u32, frame: DecodedFrame) {
        let mut guard = self.latest.lock();
        *guard = Some((display_id, frame));
        self.dirty.store(true, Ordering::Release);
    }

    pub fn take(&self) -> Option<(u32, DecodedFrame)> {
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return None;
        }
        self.latest.lock().take()
    }

    pub fn clear(&self) {
        let mut guard = self.latest.lock();
        *guard = None;
        self.dirty.store(false, Ordering::Release);
    }
}

pub struct ViewerBackendHandle {
    #[cfg(target_os = "linux")]
    report: Arc<SyncMutex<ViewerReport>>,
    cmd_tx: mpsc::UnboundedSender<ViewerCommand>,
    control: Option<Arc<AtomicBool>>,
    pub event_rx: cb::Receiver<ViewerEvent>,
    pub frames: Arc<FrameMailbox>,
}

impl ViewerBackendHandle {
    #[cfg(target_os = "linux")]
    pub fn show_video(&self, present: bool) {
        self.report.lock().video = present;
    }

    pub fn stop_control(&mut self) {
        #[cfg(target_os = "linux")]
        {
            self.report.lock().control = false;
        }
        if let Some(live) = self.control.take() {
            live.store(false, Ordering::Release);
        }
    }
    pub fn begin_control(&mut self, id: u32) {
        self.stop_control();
        let live = Arc::new(AtomicBool::new(true));
        self.send(ViewerCommand::BeginControl(id, live.clone()));
        self.control = Some(live);
        #[cfg(target_os = "linux")]
        {
            self.report.lock().control = true;
        }
    }
    pub fn send(&self, cmd: ViewerCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

enum UpstreamSender {
    Http2(hyper::client::conn::http2::SendRequest<Full<Bytes>>),
    Http1(hyper::client::conn::http1::SendRequest<Full<Bytes>>),
}

fn build_h2_builder() -> hyper::client::conn::http2::Builder<TokioExecutor> {
    let mut h2_builder = hyper::client::conn::http2::Builder::new(TokioExecutor::new());
    h2_builder
        .timer(TokioTimer::new())
        .adaptive_window(true)
        .keep_alive_interval(Some(Duration::from_secs(20)))
        .keep_alive_timeout(Duration::from_secs(10));
    h2_builder
}

struct ActiveConn {
    sender: UpstreamSender,
    exporter_key: Zeroizing<[u8; 32]>,
    alpn: String,
}

impl ActiveConn {
    fn is_ready(&self) -> bool {
        match &self.sender {
            UpstreamSender::Http2(s) => s.is_ready(),
            UpstreamSender::Http1(s) => s.is_ready(),
        }
    }
}

struct PqcViewerClient {
    #[cfg(target_os = "linux")]
    report: Arc<SyncMutex<ViewerReport>>,
    cfg: ViewerClientConfig,
    connector: TlsConnector,
    signer: Arc<ActRequestSigner>,
    conn: Mutex<Option<ActiveConn>>,
}

impl PqcViewerClient {
    fn new(cfg: ViewerClientConfig) -> Result<Self> {
        let ca_pem = std::fs::read(&cfg.ca_cert_path)
            .with_context(|| format!("failed to read CA cert {}", cfg.ca_cert_path.display()))?;
        let act_cert_pem = std::fs::read(&cfg.act_cert_path).with_context(|| {
            format!(
                "failed to read client-act cert {}",
                cfg.act_cert_path.display()
            )
        })?;
        let act_key_pem = Zeroizing::new(std::fs::read(&cfg.act_key_path).with_context(|| {
            format!(
                "failed to read client-act key {}",
                cfg.act_key_path.display()
            )
        })?);
        let key_str =
            std::str::from_utf8(&act_key_pem).context("client-act key PEM is not valid UTF-8")?;
        let signer = Arc::new(ActRequestSigner::from_pem(key_str)?);
        let pin = parse_sha384_hex(&cfg.server_cert_sha384)
            .context("invalid server_cert_sha384 / --ca-pin")?;
        let tls_cfg = build_client_tls_config(&ca_pem, &act_cert_pem, &act_key_pem, pin)?;
        Ok(Self {
            cfg,
            connector: TlsConnector::from(tls_cfg),
            signer,
            conn: Mutex::new(None),
            #[cfg(target_os = "linux")]
            report: Default::default(),
        })
    }

    // An old stream may fail after another worker has already reconnected.
    // Retire only the transport which carried that request.
    async fn forget(&self, exporter: &[u8; 32]) {
        let mut current = self.conn.lock().await;
        if current
            .as_ref()
            .is_some_and(|c| &*c.exporter_key == exporter)
        {
            *current = None;
            #[cfg(target_os = "linux")]
            self.report.lock().link.offline(LinkIssue::Interrupted);
        }
    }

    #[cfg(target_os = "linux")]
    fn current_report(&self) -> ViewerReport {
        let active = self.conn.try_lock().ok();
        let mut report = self.report.lock();
        if let Some(conn) = active {
            if matches!(
                report.link.phase,
                LinkPhase::Connecting | LinkPhase::Reconnecting
            ) {
                report.link.offline(LinkIssue::Interrupted);
            } else if report.link.phase == LinkPhase::Online
                && conn.as_ref().is_none_or(|c| match &c.sender {
                    UpstreamSender::Http2(s) => s.is_closed(),
                    UpstreamSender::Http1(s) => s.is_closed(),
                })
            {
                report.link.offline(LinkIssue::Closed);
            }
        }
        let mut snapshot = *report;
        snapshot.control &= snapshot.link.phase == LinkPhase::Online;
        snapshot.video &= snapshot.link.phase == LinkPhase::Online;
        snapshot
    }

    #[cfg(target_os = "linux")]
    async fn report_to_gateway(&self) {
        use tokio::io::AsyncWriteExt;
        let mut out = tokio::io::stdout();
        let mut previous = None;
        loop {
            let current = self.current_report();
            if previous != Some(current) {
                let Ok(mut line) = serde_json::to_vec(&current) else {
                    return;
                };
                line.push(b'\n');
                if out.write_all(&line).await.is_err() || out.flush().await.is_err() {
                    return;
                }
                previous = Some(current);
            }
            tokio::time::sleep(Duration::from_millis(350)).await;
        }
    }

    async fn dial(&self) -> Result<ActiveConn> {
        #[cfg(target_os = "linux")]
        {
            let mut report = self.report.lock();
            report.link.connecting();
            report.video = false;
            report.control = false;
        }
        let result = tokio::time::timeout(Duration::from_secs(12), self.connect())
            .await
            .context("viewer handshake timeout")
            .and_then(|r| r);
        #[cfg(target_os = "linux")]
        if let Err(e) = &result {
            let issue = if e.is::<tokio::time::error::Elapsed>() {
                LinkIssue::Timeout
            } else if e.is::<rustls::Error>()
                || e.downcast_ref::<std::io::Error>()
                    .is_some_and(|err| err.kind() == std::io::ErrorKind::InvalidData)
            {
                LinkIssue::Handshake
            } else {
                LinkIssue::Unreachable
            };
            self.report.lock().link.offline(issue);
        }
        result
    }

    async fn connect(&self) -> Result<ActiveConn> {
        let addr = self.cfg.target_addr.clone();
        #[cfg(target_os = "linux")]
        let (addr, path) = self
            .cfg
            .gateway
            .as_ref()
            .map(|rx| {
                let target = *rx.borrow();
                (target.addr.to_string(), target.path)
            })
            .unwrap_or((addr, LinkPath::Tunnel));
        #[cfg(target_os = "linux")]
        let started = Instant::now();
        let tcp = tokio::time::timeout(Duration::from_secs(8), TcpStream::connect(addr))
            .await
            .context("viewer connect timeout")?
            .context("failed to connect to phone")?;
        let _ = tcp.set_nodelay(true);
        let sni = ServerName::try_from(self.cfg.server_name.clone())
            .context("invalid server_name for SNI")?;
        let tls = self
            .connector
            .connect(sni, tcp)
            .await
            .context("CNSA 2.0 PQC mTLS handshake failed")?;

        #[cfg(target_os = "linux")]
        let elapsed = started.elapsed();
        let (_, conn) = tls.get_ref();
        let suite = conn
            .negotiated_cipher_suite()
            .ok_or_else(|| anyhow!("missing negotiated cipher suite"))?
            .suite();
        let kx = conn
            .negotiated_key_exchange_group()
            .ok_or_else(|| anyhow!("missing negotiated key exchange group"))?
            .name();
        if suite != rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
            || kx != rustls::NamedGroup::secp384r1MLKEM1024
        {
            bail!("unexpected TLS parameters suite={suite:?} kx={kx:?}");
        }
        let alpn = conn
            .alpn_protocol()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_else(|| "http/1.1".to_string());
        let exporter_key = export_client_keying_material(conn)?;

        let io = TokioIo::new(tls);
        let sender = if alpn == "h2" {
            let (s, driver) = build_h2_builder()
                .handshake(io)
                .await
                .context("HTTP/2 handshake failed")?;
            tokio::spawn(async move {
                if let Err(e) = driver.await {
                    warn!(error = %e, "viewer h2 driver ended");
                }
            });
            UpstreamSender::Http2(s)
        } else {
            let (s, driver) = hyper::client::conn::http1::handshake(io)
                .await
                .context("HTTP/1.1 handshake failed")?;
            tokio::spawn(async move {
                if let Err(e) = driver.await {
                    warn!(error = %e, "viewer h1 driver ended");
                }
            });
            UpstreamSender::Http1(s)
        };

        #[cfg(target_os = "linux")]
        self.report.lock().link.online(path, elapsed);
        Ok(ActiveConn {
            sender,
            exporter_key,
            alpn,
        })
    }

    async fn send_request(
        &self,
        method: Method,
        path_and_query: &str,
        extra_headers: &HeaderMap,
        body_bytes: Bytes,
        sign_act: bool,
    ) -> Result<Response<Incoming>> {
        let host_val =
            HeaderValue::from_str(&self.cfg.server_name).context("invalid server_name header")?;
        let parsed_pq = Uri::try_from(path_and_query)
            .with_context(|| format!("invalid path_and_query '{path_and_query}'"))?;
        let path_str = parsed_pq.path();
        let query_str = parsed_pq.query().unwrap_or("");
        let body_hash = if sign_act {
            Some(sha384(&body_bytes))
        } else {
            None
        };

        for attempt in 0..2 {
            let (h2_sender, alpn, exporter_key) = {
                let mut guard = self.conn.lock().await;
                let need_dial = match guard.as_ref() {
                    None => true,
                    Some(u) => !u.is_ready(),
                };
                if need_dial {
                    *guard = None;
                    *guard = Some(self.dial().await?);
                }
                let active = guard.as_ref().unwrap();
                let alpn = active.alpn.clone();
                let exporter_key = active.exporter_key.clone();
                let h2 = match &active.sender {
                    UpstreamSender::Http2(s) => Some(s.clone()),
                    UpstreamSender::Http1(_) => None,
                };
                (h2, alpn, exporter_key)
            };

            let mut req_builder = Request::builder().method(method.clone());
            if alpn == "h2" {
                let uri_str = format!("https://{}{}", self.cfg.server_name, path_and_query);
                req_builder = req_builder.uri(Uri::try_from(uri_str)?);
            } else {
                req_builder = req_builder
                    .uri(Uri::try_from(path_and_query)?)
                    .header(http::header::HOST, host_val.clone());
            }

            for (k, v) in extra_headers {
                req_builder = req_builder.header(k, v);
            }

            if sign_act && let Some(ref b_hash) = body_hash {
                let ts = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs() as i64;
                let nonce = generate_act_nonce()?;
                let transcript = build_act_transcript(
                    method.as_str(),
                    path_str,
                    query_str,
                    "",
                    ts,
                    &nonce,
                    &exporter_key,
                    b_hash,
                );
                let sig_b64 = self.signer.sign_transcript(&transcript)?;
                req_builder = req_builder
                    .header(HEADER_ACT_TS, ts.to_string())
                    .header(HEADER_ACT_NONCE, nonce)
                    .header(HEADER_ACT_SIG, sig_b64);
            }

            let req = req_builder.body(Full::new(body_bytes.clone()))?;
            let send_res = if let Some(mut s) = h2_sender {
                match s.ready().await {
                    Ok(()) => s
                        .send_request(req)
                        .await
                        .context("viewer h2 send_request failed"),
                    Err(e) => Err(anyhow!("viewer h2 not ready: {e}")),
                }
            } else {
                let mut guard = self.conn.lock().await;
                match guard.as_mut() {
                    Some(ActiveConn {
                        sender: UpstreamSender::Http1(s),
                        exporter_key: current,
                        ..
                    }) if current.as_ref() == exporter_key.as_ref() => {
                        s.ready().await.context("viewer h1 not ready")?;
                        s.send_request(req)
                            .await
                            .context("viewer h1 send_request failed")
                    }
                    _ => Err(anyhow!("viewer h1 connection missing")),
                }
            };

            match send_res {
                Ok(resp) => return Ok(resp),
                Err(e) if attempt == 0 && matches!(method, Method::GET | Method::HEAD) => {
                    warn!(error = %e, "viewer PQC request failed; reconnecting once");
                    self.forget(&exporter_key).await;
                }
                Err(e) => {
                    self.forget(&exporter_key).await;
                    return Err(e)
                        .context("request outcome unknown; check device state before retrying");
                }
            }
        }
        unreachable!()
    }

    async fn post_json(
        &self,
        path: &str,
        payload: serde_json::Value,
        sign_act: bool,
    ) -> Result<()> {
        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        );
        hdrs.insert(
            http::header::ACCEPT,
            HeaderValue::from_static("application/json"),
        );
        let resp = self
            .send_request(
                Method::POST,
                path,
                &hdrs,
                Bytes::from(payload.to_string()),
                sign_act,
            )
            .await?;
        let status = resp.status();
        let body = resp
            .into_body()
            .collect()
            .await
            .map(|c| String::from_utf8_lossy(&c.to_bytes()).into_owned())
            .unwrap_or_default();
        if !status.is_success() {
            bail!(
                "POST {path} returned HTTP {}: {}",
                status.as_u16(),
                body.trim()
            );
        }
        Ok(())
    }

    async fn fetch_app_icon_png(&self, display_id: u32) -> Result<Option<Vec<u8>>> {
        let path = format!("/internal/vd/{display_id}/icon");
        let mut hdrs = HeaderMap::new();
        hdrs.insert(http::header::ACCEPT, HeaderValue::from_static("image/png"));
        let resp = self
            .send_request(Method::GET, &path, &hdrs, Bytes::new(), false)
            .await?;
        let status = resp.status();
        if status == StatusCode::NOT_FOUND || status == StatusCode::FORBIDDEN {
            warn!(display_id, status = %status, "app icon endpoint returned non-200 status");
            let _ = resp.into_body().collect().await;
            return Ok(None);
        }
        if status != StatusCode::OK {
            warn!(display_id, status = %status, "app icon endpoint returned unexpected status");
            let _ = resp.into_body().collect().await;
            bail!("GET {path} returned HTTP {}", status.as_u16());
        }

        let mut out = Vec::new();
        let mut body = resp.into_body();
        while let Some(frame_res) = body.frame().await {
            let frame = frame_res.context("reading app icon chunk")?;
            if let Some(chunk) = frame.data_ref() {
                if out.len().saturating_add(chunk.len()) > MAX_APP_ICON_BYTES {
                    bail!("app icon exceeded {MAX_APP_ICON_BYTES} bytes limit");
                }
                out.extend_from_slice(chunk);
            }
        }
        if !is_valid_png_icon_bytes(&out) {
            return Ok(None);
        }
        Ok(Some(out))
    }
}

const MAX_APP_ICON_BYTES: usize = 256 * 1024;
const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

fn is_valid_png_icon_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= PNG_MAGIC.len()
        && bytes.len() <= MAX_APP_ICON_BYTES
        && &bytes[..PNG_MAGIC.len()] == PNG_MAGIC
}

/// Incremental line/event SSE parser safe across multi-byte UTF-8 frame splits.
#[derive(Default)]
struct SseParser {
    raw_buf: Vec<u8>,
    data_lines: Vec<String>,
}

impl SseParser {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        self.raw_buf.extend_from_slice(chunk);
        while let Some(pos) = self.raw_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = self.raw_buf.drain(..=pos).collect();
            let decoded = String::from_utf8_lossy(&line_bytes);
            let line = decoded.trim_end_matches(['\r', '\n']);
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    let joined = self.data_lines.join("\n");
                    if !joined.trim().is_empty() {
                        out.push(joined);
                    }
                    self.data_lines.clear();
                }
            } else if let Some(rest) = line.strip_prefix("data:") {
                self.data_lines.push(rest.trim_start().to_string());
            }
        }
        out
    }
}

enum DecoderTaskMsg {
    Init {
        display_id: u32,
        codec_id: u8,
    },
    DimensionChange,
    Packet {
        display_id: u32,
        pts_us: u64,
        flags: u32,
        payload: Vec<u8>,
    },
    Reset,
}

fn spawn_decoder_thread(frames: Arc<FrameMailbox>) -> cb::Sender<DecoderTaskMsg> {
    let (tx, rx) = cb::bounded::<DecoderTaskMsg>(64);
    std::thread::Builder::new()
        .name("pmcp-video-decoder".into())
        .spawn(move || {
            let mut decoder: Option<VideoDecoder> = None;
            let mut active_id: u32 = 0;
            while let Ok(msg) = rx.recv() {
                match msg {
                    DecoderTaskMsg::Init {
                        display_id,
                        codec_id,
                    } => {
                        active_id = display_id;
                        match VideoDecoder::new(codec_id) {
                            Ok(d) => decoder = Some(d),
                            Err(e) => {
                                warn!(display_id, codec_id, error = %e, "failed to create VideoDecoder");
                                decoder = None;
                            }
                        }
                    }
                    DecoderTaskMsg::DimensionChange => {
                        if let Some(ref mut d) = decoder
                            && let Err(e) = d.reset_for_dimension_change() {
                                warn!(error = %e, "failed to reset VideoDecoder on dimension change");
                            }
                    }
                    DecoderTaskMsg::Packet {
                        display_id,
                        pts_us,
                        flags,
                        payload,
                    } => {
                        if display_id != active_id {
                            continue;
                        }
                        if let Some(ref mut d) = decoder {
                            match d.decode_packet(pts_us, flags, &payload) {
                                Ok(decoded_list) => {
                                    for frame in decoded_list {
                                        frames.store(display_id, frame);
                                    }
                                }
                                Err(e) => {
                                    warn!(display_id, error = %e, "video decode error");
                                }
                            }
                        }
                    }
                    DecoderTaskMsg::Reset => {
                        decoder = None;
                        active_id = 0;
                        frames.clear();
                    }
                }
            }
        })
        .expect("failed to spawn decoder thread");
    tx
}

pub fn start_viewer_backend(cfg: ViewerClientConfig) -> Result<ViewerBackendHandle> {
    // Validate TLS certs & pin eagerly before opening the GPUI window!
    let client = Arc::new(PqcViewerClient::new(cfg)?);
    #[cfg(target_os = "linux")]
    let report = client.report.clone();
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ViewerCommand>();
    let (event_tx, event_rx) = cb::unbounded::<ViewerEvent>();
    let frames = Arc::new(FrameMailbox::default());
    let frames_bg = frames.clone();

    std::thread::Builder::new()
        .name("pmcp-view-net".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .expect("failed to build viewer tokio runtime");

            rt.block_on(async move {
                #[cfg(target_os = "linux")]
                if client.cfg.gateway.is_some() {
                    let reporter = client.clone();
                    tokio::spawn(async move { reporter.report_to_gateway().await; });
                }
                let (selected_tx, selected_rx) = watch::channel::<Option<u32>>(None);
                let (paused_tx, paused_rx) = watch::channel::<bool>(false);
                let (shutdown_tx, shutdown_rx) = watch::channel::<bool>(false);

                let decoder_tx = spawn_decoder_thread(frames_bg.clone());

                // 1) SSE task: GET /internal/vd/events
                let sse_client = client.clone();
                let sse_ev_tx = event_tx.clone();
                let sse_selected_tx = selected_tx.clone();
                let sse_paused_tx = paused_tx.clone();
                let mut sse_shutdown = shutdown_rx.clone();
                tokio::spawn(async move {
                    let mut backoff = Duration::from_millis(250);
                    let mut seen_first_snap = false;
                    let mut last_preview_open_seq: u64 = 0;
                    let fetched_icons: Arc<Mutex<HashSet<(u32, String)>>> =
                        Arc::new(Mutex::new(HashSet::new()));
                    loop {
                        if *sse_shutdown.borrow() {
                            break;
                        }
                        let _ = sse_ev_tx.send(ViewerEvent::ConnectionStatus(ConnState::Connecting));
                        let mut hdrs = HeaderMap::new();
                        hdrs.insert(
                            http::header::ACCEPT,
                            HeaderValue::from_static("text/event-stream"),
                        );
                        match sse_client
                            .send_request(Method::GET, "/internal/vd/events", &hdrs, Bytes::new(), false)
                            .await
                        {
                            Ok(resp) if resp.status() == StatusCode::OK => {
                                let _ = sse_ev_tx
                                    .send(ViewerEvent::ConnectionStatus(ConnState::Connected));
                                let connected_at = Instant::now();
                                let mut body = resp.into_body();
                                let mut parser = SseParser::default();
                                loop {
                                    tokio::select! {
                                        _ = sse_shutdown.changed() => {
                                            if *sse_shutdown.borrow() {
                                                return;
                                            }
                                        }
                                        frame_opt = body.frame() => {
                                            match frame_opt {
                                                Some(Ok(frame)) => {
                                                    if let Some(data) = frame.data_ref() {
                                                        for raw_ev in parser.push(data) {
                                                            if let Ok(snap) = serde_json::from_str::<VdEventsSnapshot>(&raw_ev) {
                                                                let _ = sse_paused_tx.send(snap.act_paused);
                                                                let focus_valid = snap
                                                                    .preview_focus_display_id
                                                                    .filter(|&fid| {
                                                                        fid > 0
                                                                            && snap.active_displays.iter().any(|d| {
                                                                                d.active && d.display_id == Some(fid)
                                                                            })
                                                                    });
                                                                let phone_requested_focus = if !seen_first_snap {
                                                                    seen_first_snap = true;
                                                                    last_preview_open_seq = snap.preview_open_seq;
                                                                    focus_valid.is_some()
                                                                } else if snap.preview_open_seq > last_preview_open_seq {
                                                                    last_preview_open_seq = snap.preview_open_seq;
                                                                    focus_valid.is_some()
                                                                } else {
                                                                    if snap.preview_open_seq < last_preview_open_seq {
                                                                        last_preview_open_seq = snap.preview_open_seq;
                                                                    }
                                                                    false
                                                                };

                                                                if phone_requested_focus {
                                                                    if let Some(fid) = focus_valid {
                                                                        let _ = sse_selected_tx.send(Some(fid));
                                                                    }
                                                                } else {
                                                                    // Auto-select first active VD if current selection vanished
                                                                    let cur = *sse_selected_tx.borrow();
                                                                    let still_valid = cur.is_some_and(|id| {
                                                                        snap.active_displays.iter().any(|d| d.active && d.display_id == Some(id))
                                                                    });
                                                                    if !still_valid {
                                                                        let next_id = focus_valid.or_else(|| {
                                                                            snap.active_displays
                                                                                .iter()
                                                                                .find(|d| d.active && d.display_id.unwrap_or(0) > 0)
                                                                                .and_then(|d| d.display_id)
                                                                        });
                                                                        let _ = sse_selected_tx.send(next_id);
                                                                    }
                                                                }

                                                                // Fetch unseen real Android app icons over the persistent HTTP/2 connection
                                                                let active_ids: HashSet<u32> = snap
                                                                    .active_displays
                                                                    .iter()
                                                                    .filter(|d| d.active)
                                                                    .filter_map(|d| d.display_id.filter(|&id| id > 0))
                                                                    .collect();
                                                                let mut to_fetch = Vec::new();
                                                                {
                                                                    let mut guard = fetched_icons.lock().await;
                                                                    guard.retain(|(did, _)| active_ids.contains(did));
                                                                    for vd in &snap.active_displays {
                                                                        if !vd.active {
                                                                            continue;
                                                                        }
                                                                        let Some(did) = vd.display_id.filter(|&id| id > 0) else {
                                                                            continue;
                                                                        };
                                                                        let Some(sha) = vd
                                                                            .icon_sha256
                                                                            .as_deref()
                                                                            .map(str::trim)
                                                                            .filter(|s| !s.is_empty())
                                                                        else {
                                                                            continue;
                                                                        };
                                                                        let key = (did, sha.to_string());
                                                                        if guard.insert(key.clone()) {
                                                                            to_fetch.push(key);
                                                                        }
                                                                    }
                                                                }
                                                                for (did, sha) in to_fetch {
                                                                    let c = sse_client.clone();
                                                                    let ev_tx = sse_ev_tx.clone();
                                                                    let seen_set = fetched_icons.clone();
                                                                    tokio::spawn(async move {
                                                                        match c.fetch_app_icon_png(did).await {
                                                                            Ok(Some(png_bytes)) => {
                                                                                info!(
                                                                                    display_id = did,
                                                                                    bytes = png_bytes.len(),
                                                                                    "loaded real Android app icon"
                                                                                );
                                                                                let _ = ev_tx.send(ViewerEvent::AppIcon {
                                                                                    display_id: did,
                                                                                    icon_sha256: sha,
                                                                                    png_bytes,
                                                                                });
                                                                            }
                                                                            Ok(None) => {}
                                                                            Err(e) => {
                                                                                warn!(display_id = did, error = %e, "app icon fetch failed");
                                                                                seen_set.lock().await.remove(&(did, sha));
                                                                            }
                                                                        }
                                                                    });
                                                                }

                                                                let _ = sse_ev_tx.send(ViewerEvent::VdState(snap));
                                                            }
                                                        }
                                                    }
                                                }
                                                Some(Err(e)) => {
                                                    warn!(error = %e, "VD events SSE read error");
                                                    break;
                                                }
                                                None => break,
                                            }
                                        }
                                    }
                                }
                                if connected_at.elapsed() >= Duration::from_secs(5) {
                                    backoff = Duration::from_millis(250);
                                }
                            }
                            Ok(resp) => {
                                warn!(status = %resp.status(), "GET /internal/vd/events rejected");
                                let _ = sse_ev_tx.send(ViewerEvent::ConnectionStatus(
                                    ConnState::Rejected(resp.status().as_u16()),
                                ));
                                let _ = resp.into_body().collect().await;
                            }
                            Err(e) => {
                                warn!(error = %e, "GET /internal/vd/events failed");
                                let _ = sse_ev_tx
                                    .send(ViewerEvent::ConnectionStatus(ConnState::WaitingForPhone));
                            }
                        }

                        tokio::select! {
                            _ = sse_shutdown.changed() => {
                                if *sse_shutdown.borrow() {
                                    break;
                                }
                            }
                            _ = tokio::time::sleep(backoff) => {}
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(5));
                    }
                });

                // 2) Stream worker: GET /internal/vd/{id}/stream
                let stream_client = client.clone();
                let stream_ev_tx = event_tx.clone();
                let mut stream_sel_rx = selected_rx.clone();
                let mut stream_paused_rx = paused_rx.clone();
                let mut stream_shutdown = shutdown_rx.clone();
                let stream_dec_tx = decoder_tx.clone();
                let stream_frames = frames_bg.clone();
                tokio::spawn(async move {
                    let mut backoff = Duration::from_millis(200);
                    loop {
                        if *stream_shutdown.borrow() {
                            break;
                        }
                        let target_id = *stream_sel_rx.borrow();
                        let is_paused = *stream_paused_rx.borrow();
                        let Some(display_id) = target_id.filter(|&id| id > 0 && !is_paused) else {
                            let _ = stream_dec_tx.try_send(DecoderTaskMsg::Reset);
                            stream_frames.clear();
                            tokio::select! {
                                _ = stream_sel_rx.changed() => {}
                                _ = stream_paused_rx.changed() => {}
                                _ = stream_shutdown.changed() => {}
                            }
                            backoff = Duration::from_millis(200);
                            continue;
                        };

                        let path = format!(
                            "/internal/vd/{display_id}/stream?codec={}&bitrate={}&fps={}",
                            stream_client.cfg.codec,
                            stream_client.cfg.bitrate,
                            stream_client.cfg.fps
                        );
                        let mut hdrs = HeaderMap::new();
                        hdrs.insert(
                            http::header::ACCEPT,
                            HeaderValue::from_static("application/octet-stream"),
                        );
                        hdrs.insert("x-prism-viewer", HeaderValue::from_static("1"));

                        let started_at = Instant::now();
                        match stream_client
                            .send_request(Method::GET, &path, &hdrs, Bytes::new(), false)
                            .await
                        {
                            Ok(resp) if resp.status() == StatusCode::OK => {
                                info!(display_id, path = %path, "connected to PMV1 PQC video stream");
                                let view_only = resp.headers().get("x-prism-view-only").is_some_and(|h| h == "1");
                                let mut body = resp.into_body();
                                let mut reader = Pmv1StreamReader::default();

                                'stream: loop {
                                    tokio::select! {
                                        _ = stream_sel_rx.changed() => {
                                            if *stream_sel_rx.borrow() != Some(display_id) {
                                                break;
                                            }
                                        }
                                        _ = stream_paused_rx.changed() => {
                                            if *stream_paused_rx.borrow() {
                                                break;
                                            }
                                        }
                                        _ = stream_shutdown.changed() => {
                                            if *stream_shutdown.borrow() {
                                                return;
                                            }
                                        }
                                        frame_opt = body.frame() => {
                                            match frame_opt {
                                                Some(Ok(frame)) => {
                                                    if let Some(chunk) = frame.data_ref() {
                                                        match reader.push(chunk) {
                                                            Ok(events) => {
                                                                for ev in events {
                                                                    match ev {
                                                                        Pmv1Event::Header(hdr) => {
                                                                            let _ = stream_ev_tx.send(ViewerEvent::StreamAccess {
                                                                                display_id,
                                                                                blocked: None,
                                                                                view_only,
                                                                            });
                                                                            let _ = stream_ev_tx.send(ViewerEvent::StreamDimensions {
                                                                                display_id,
                                                                                width: hdr.width,
                                                                                height: hdr.height,
                                                                            });
                                                                            let _ = stream_dec_tx.send(DecoderTaskMsg::Init {
                                                                                display_id,
                                                                                codec_id: hdr.codec_id,
                                                                            });
                                                                        }
                                                                        Pmv1Event::Packet { header, payload } => {
                                                                            if header.flags & PMV1_FLAG_PAUSED_SENSITIVE != 0 {
                                                                                // PMV1 deliberately has a single stop flag. Only the
                                                                                // next authenticated request identifies the reason.
                                                                                stream_frames.clear();
                                                                                let _ = stream_dec_tx.send(DecoderTaskMsg::Reset);
                                                                                let _ = stream_ev_tx.send(ViewerEvent::StreamAccess {
                                                                                    display_id,
                                                                                    blocked: Some(StreamBlock::Checking),
                                                                                    view_only: false,
                                                                                });
                                                                                break 'stream;
                                                                            }
                                                                            if header.flags & PMV1_FLAG_DIMENSION_CHANGE != 0 {
                                                                                if let Ok((nw, nh)) = parse_dimension_change_payload(&payload) {
                                                                                    let _ = stream_ev_tx.send(ViewerEvent::StreamDimensions {
                                                                                        display_id,
                                                                                        width: nw,
                                                                                        height: nh,
                                                                                    });
                                                                                    let _ = stream_dec_tx.send(DecoderTaskMsg::DimensionChange);
                                                                                }
                                                                                continue;
                                                                            }
                                                                            let _ = stream_dec_tx.send(DecoderTaskMsg::Packet {
                                                                                display_id,
                                                                                pts_us: header.pts_us,
                                                                                flags: header.flags,
                                                                                payload,
                                                                            });
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                            Err(e) => {
                                                                warn!(display_id, error = %e, "PMV1 stream parse error");
                                                                break;
                                                            }
                                                        }
                                                    }
                                                }
                                                Some(Err(e)) => {
                                                    warn!(display_id, error = %e, "PMV1 stream body error");
                                                    break;
                                                }
                                                None => break,
                                            }
                                        }
                                    }
                                }
                                stream_frames.clear();
                                let _ = stream_dec_tx.send(DecoderTaskMsg::Reset);
                                let _ = stream_ev_tx.send(ViewerEvent::StreamEnded(display_id));
                                if started_at.elapsed() >= Duration::from_secs(3) {
                                    backoff = Duration::from_millis(200);
                                }
                            }
                            Ok(resp) => {
                                let check = resp.headers().get("x-prism-viewer-check").cloned();
                                let status = resp.status();
                                let body = resp
                                    .into_body()
                                    .collect()
                                    .await
                                    .map(|c| String::from_utf8_lossy(&c.to_bytes()).into_owned())
                                    .unwrap_or_default();
                                if status == StatusCode::FORBIDDEN {
                                    stream_frames.clear();
                                    let _ = stream_dec_tx.send(DecoderTaskMsg::Reset);
                                    let _ = stream_ev_tx.send(ViewerEvent::StreamAccess {
                                        display_id,
                                        blocked: Some(StreamBlock::from_forbidden(&body).with_check(check.as_ref())),
                                        view_only: false,
                                    });
                                } else {
                                    warn!(display_id, %status, "video stream request rejected");
                                }
                            }
                            Err(e) => {
                                warn!(display_id, error = %e, "video stream dial failed");
                            }
                        }

                        if *stream_sel_rx.borrow() != Some(display_id) || *stream_paused_rx.borrow()
                        {
                            backoff = Duration::from_millis(200);
                            continue;
                        }

                        tokio::select! {
                            _ = stream_sel_rx.changed() => { backoff = Duration::from_millis(200); }
                            _ = stream_paused_rx.changed() => {}
                            _ = stream_shutdown.changed() => {}
                            _ = tokio::time::sleep(backoff) => {
                                backoff = (backoff * 2).min(Duration::from_secs(2));
                            }
                        }
                    }
                });

                // 3) Single ordered FIFO interactive input worker (touch down/move/up/cancel,
                //    scroll, key, commit_text) with 8ms move coalescing and zero-drop ordering!
                let (input_tx, input_rx) = mpsc::unbounded_channel::<InteractiveInput>();
                let input_client = client.clone();
                let input_shutdown = shutdown_rx.clone();
                let input_events = event_tx.clone();
                tokio::spawn(async move {
                    let mut mode = None;
                    run_ordered_input_worker(input_rx, input_shutdown, move |ev| {
                        let c = input_client.clone();
                        let events = input_events.clone();
                        if let InteractiveInput::BeginControl(id, live) = &ev {
                            mode = Some((*id, live.clone()));
                        }
                        let current = mode.clone();
                        async move {
                            let Some((id, live)) = current else { return };
                            if !live.load(Ordering::Acquire) { return; }
                            let (display_id, body) = match ev {
                                InteractiveInput::BeginControl(..) => return,
                                InteractiveInput::Touch {display_id, phase, x, y} =>
                                    (display_id, serde_json::json!({"action":"touch","phase":phase,"x":x,"y":y})),
                                InteractiveInput::Scroll {display_id, x,y,dx,dy} =>
                                    (display_id, serde_json::json!({"action":"scroll","x":x,"y":y,"dx":dx,"dy":dy})),
                                InteractiveInput::Key {display_id,keycode} =>
                                    (display_id, serde_json::json!({"action":"key","keycode":keycode})),
                                InteractiveInput::CommitText {display_id,text} =>
                                    (display_id, serde_json::json!({"action":"commit_text","text":text})),
                            };
                            if id != display_id { return; }
                            let path = format!("/internal/vd/{id}/input");
                            // A rejected DOWN or failed text commit must consume all
                            // subsequent queued events, including UP and ENTER.
                            if c.post_json(&path, body, false).await.is_err()
                                && live.swap(false, Ordering::AcqRel) {
                                let _ = events.send(ViewerEvent::ControlFailed(ControlAction::Input));
                            }
                        }
                    })
                    .await;
                });

                // 4) Main command dispatcher (control actions spawn independently so 熔断/锁定 never block)
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        ViewerCommand::BeginControl(id, live) => {
                            let _ = input_tx.send(InteractiveInput::BeginControl(id, live));
                        }
                        ViewerCommand::Shutdown => {
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                        ViewerCommand::SelectDisplay(id) => {
                            let _ = selected_tx.send(id);
                        }
                        ViewerCommand::Touch {
                            display_id,
                            phase,
                            x,
                            y,
                        } => {
                            let _ = input_tx.send(InteractiveInput::Touch {
                                display_id,
                                phase,
                                x,
                                y,
                            });
                        }
                        ViewerCommand::Scroll {
                            display_id,
                            x,
                            y,
                            dx,
                            dy,
                        } => {
                            let _ = input_tx.send(InteractiveInput::Scroll {
                                display_id,
                                x,
                                y,
                                dx,
                                dy,
                            });
                        }
                        ViewerCommand::Key {
                            display_id,
                            keycode,
                        } => {
                            let _ = input_tx.send(InteractiveInput::Key {
                                display_id,
                                keycode,
                            });
                        }
                        ViewerCommand::CommitText { display_id, text } => {
                            let _ = input_tx.send(InteractiveInput::CommitText {
                                display_id,
                                text,
                            });
                        }
                        ViewerCommand::DestroyVd { display_id } => {
                            let c = client.clone();
                            let ev_tx = event_tx.clone();
                            tokio::spawn(async move {
                                let path = format!("/internal/vd/{display_id}/input");
                                let body = serde_json::json!({ "action": "destroy" });
                                if let Err(e) = c.post_json(&path, body, false).await {
                                    warn!(error = %e, "viewer control failed (Close)");
                                    let _ = ev_tx.send(ViewerEvent::ControlFailed(ControlAction::Close));
                                }
                            });
                        }
                        ViewerCommand::RelaunchVd { display_id } => {
                            let c = client.clone();
                            let ev_tx = event_tx.clone();
                            tokio::spawn(async move {
                                let path = format!("/internal/vd/{display_id}/input");
                                let body = serde_json::json!({ "action": "relaunch" });
                                if let Err(e) = c.post_json(&path, body, false).await {
                                    warn!(error = %e, "viewer control failed (Relaunch)");
                                    let _ = ev_tx.send(ViewerEvent::ControlFailed(ControlAction::Relaunch));
                                }
                            });
                        }
                        ViewerCommand::ReopenHandoff(key) => {
                            let c = client.clone();
                            let ev_tx = event_tx.clone();
                            tokio::spawn(async move {
                                // Only a user click initiates this signed, non-retried POST.
                                // A fresh SSE snapshot selects the replacement on success.
                                let body = serde_json::json!(key);
                                if let Err(e) = c.post_json("/internal/vd/reopen", body, true).await {
                                    let action = if e.to_string().contains("FOREGROUND_CONFLICT") {
                                        ControlAction::PhoneInUse
                                    } else {
                                        ControlAction::Reopen
                                    };
                                    let _ = ev_tx.send(ViewerEvent::ReopenFailed(key, action));
                                }
                            });
                        }
                    }
                }
            });
        })
        .context("failed to spawn viewer backend network thread")?;

    Ok(ViewerBackendHandle {
        #[cfg(target_os = "linux")]
        report,
        cmd_tx,
        control: None,
        event_rx,
        frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ordered_input_worker_preserves_fifo_coalesces_moves_and_discards_stale_move_before_up()
    {
        let (tx, rx) = mpsc::unbounded_channel();
        let (sd_tx, sd_rx) = watch::channel(false);
        let log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let log_c = log.clone();

        let worker = tokio::spawn(async move {
            run_ordered_input_worker(rx, sd_rx, move |ev| {
                let log = log_c.clone();
                async move {
                    let label = match ev {
                        InteractiveInput::BeginControl(..) => return,
                        InteractiveInput::Touch { phase, x, y, .. } => {
                            if phase == "down" {
                                // Simulate slow 25ms dumpsys gate on `down`: `up`/`move` must still NEVER overtake it!
                                tokio::time::sleep(Duration::from_millis(25)).await;
                            }
                            format!("touch:{phase}:{x:.0},{y:.0}")
                        }
                        InteractiveInput::CommitText { text, .. } => {
                            tokio::time::sleep(Duration::from_millis(15)).await;
                            format!("text:{text}")
                        }
                        InteractiveInput::Key { keycode, .. } => format!("key:{keycode}"),
                        InteractiveInput::Scroll { dy, .. } => format!("scroll:{dy:.0}"),
                    };
                    log.lock().await.push(label);
                }
            })
            .await;
        });

        // 1) Fast gesture: down -> multiple moves -> up (moves queued before up MUST be discarded; down MUST beat up!)
        tx.send(InteractiveInput::Touch {
            display_id: 7,
            phase: "down",
            x: 100.0,
            y: 200.0,
        })
        .unwrap();
        tx.send(InteractiveInput::Touch {
            display_id: 7,
            phase: "move",
            x: 110.0,
            y: 210.0,
        })
        .unwrap();
        tx.send(InteractiveInput::Touch {
            display_id: 7,
            phase: "move",
            x: 120.0,
            y: 220.0,
        })
        .unwrap();
        tx.send(InteractiveInput::Touch {
            display_id: 7,
            phase: "up",
            x: 120.0,
            y: 220.0,
        })
        .unwrap();

        // 2) CommitText followed immediately by Enter key: Enter MUST NEVER overtake CommitText!
        tx.send(InteractiveInput::CommitText {
            display_id: 7,
            text: "你好".into(),
        })
        .unwrap();
        tx.send(InteractiveInput::Key {
            display_id: 7,
            keycode: 66,
        })
        .unwrap();

        drop(tx);
        worker.await.unwrap();
        let _ = sd_tx.send(true);

        let recorded = log.lock().await.clone();
        assert_eq!(
            recorded,
            vec![
                "touch:down:100,200",
                "touch:up:120,220",
                "text:你好",
                "key:66",
            ]
        );
    }

    #[test]
    fn each_control_mode_has_a_fresh_revocable_lease() {
        let (cmd_tx, mut rx) = mpsc::unbounded_channel();
        let mut backend = ViewerBackendHandle {
            #[cfg(target_os = "linux")]
            report: Default::default(),
            cmd_tx,
            control: None,
            event_rx: cb::unbounded().1,
            frames: Arc::new(FrameMailbox::default()),
        };
        assert!(backend.control.is_none());
        backend.begin_control(7);
        let ViewerCommand::BeginControl(7, old) = rx.try_recv().unwrap() else {
            panic!()
        };
        backend.begin_control(8);
        let ViewerCommand::BeginControl(8, next) = rx.try_recv().unwrap() else {
            panic!()
        };
        assert!(!old.load(Ordering::Acquire) && next.load(Ordering::Acquire));
        backend.stop_control();
        assert!(!next.load(Ordering::Acquire));
    }
    #[test]
    fn only_pending_assistance_accepts_a_six_digit_comparison() {
        let code = HeaderValue::from_static("012345");
        assert_eq!(
            StreamBlock::Assistance.with_check(Some(&code)),
            StreamBlock::VerifyDesktop(12345)
        );
        assert_eq!(
            StreamBlock::Sensitive.with_check(Some(&code)),
            StreamBlock::Sensitive
        );
        for bad in ["+12345", "12345", "1234567"] {
            assert_eq!(
                StreamBlock::Assistance.with_check(Some(&HeaderValue::from_static(bad))),
                StreamBlock::Assistance
            );
        }
    }

    #[test]
    fn vd_events_snapshot_parses_preview_focus_fields_and_defaults() {
        let with_focus: VdEventsSnapshot = serde_json::from_str(
            r#"{"active_displays":[],"act_paused":false,"preview_open_seq":4,"preview_focus_display_id":85}"#,
        )
        .unwrap();
        assert_eq!(with_focus.preview_open_seq, 4);
        assert_eq!(with_focus.preview_focus_display_id, Some(85));

        let legacy: VdEventsSnapshot =
            serde_json::from_str(r#"{"active_displays":[],"act_paused":false}"#).unwrap();
        assert_eq!(legacy.preview_open_seq, 0);
        assert_eq!(legacy.phone_handoff, None);
        let transferred: VdEventsSnapshot = serde_json::from_str(
            r#"{"active_displays":[],"phone_handoff":{"display_id":12,"closed_at_ms":123}}"#,
        )
        .unwrap();
        assert_eq!(transferred.phone_handoff.unwrap().display_id, 12);
        assert_eq!(legacy.preview_focus_display_id, None);
    }

    #[test]
    fn png_icon_validator_checks_magic_and_cap() {
        let mut valid = Vec::from(*PNG_MAGIC);
        valid.extend_from_slice(&[0u8; 32]);
        assert!(is_valid_png_icon_bytes(&valid));
        assert!(!is_valid_png_icon_bytes(b"not a png"));
        let mut oversized = Vec::from(*PNG_MAGIC);
        oversized.resize(MAX_APP_ICON_BYTES + 1, 0);
        assert!(!is_valid_png_icon_bytes(&oversized));
    }

    #[tokio::test]
    async fn h2_builder_handshake_with_keepalive_timer_does_not_panic() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let (client_io, mut peer_io) = tokio::io::duplex(16 * 1024);

        // Minimal HTTP/2 peer preface responder (sends empty SETTINGS frame + drains client preface)
        let peer_task = tokio::spawn(async move {
            // HTTP/2 empty SETTINGS frame (length=0, type=0x04, flags=0x00, stream_id=0)
            peer_io
                .write_all(&[0, 0, 0, 4, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut buf = [0u8; 256];
            let _ = tokio::time::timeout(Duration::from_millis(100), peer_io.read(&mut buf)).await;
            tokio::time::sleep(Duration::from_millis(40)).await;
        });

        let (mut sender, conn) = build_h2_builder()
            .handshake::<_, Full<Bytes>>(TokioIo::new(client_io))
            .await
            .expect("HTTP/2 handshake with TokioTimer must succeed without panicking");

        let driver = tokio::spawn(async move {
            let _ = conn.await;
        });

        sender
            .ready()
            .await
            .expect("HTTP/2 sender must become ready with timer configured");

        drop(sender);
        let _ = tokio::time::timeout(Duration::from_secs(1), driver).await;
        let _ = tokio::time::timeout(Duration::from_secs(1), peer_task).await;
    }
}
