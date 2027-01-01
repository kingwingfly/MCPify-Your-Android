//! Desktop-only control plane. No TCP listener, phone credentials, arbitrary
//! MCP calls or user-provided executable paths are exposed here.
use super::{
    ClientRole, PqcMtlsClient, Route, UnixListener, UnixStream, config, observe, owner_uid,
};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use phone_mcp_core::{client_config::ClientFormat, desktop::ConnectedClient, types::BindingId};
use phone_mcp_core::{
    desktop::{
        Activity, AdbLink, Connection, CurrentTask, Event, MAX_COMMAND, MAX_REPLY, Outcome,
        ProbeIssue, Request, RouteInfo, SessionGrant, Snapshot, ToolAction, link::LanCheck,
    },
    enrollment::certificate_expiry,
    pqc::write_secret_file,
};
use std::sync::OnceLock;
use std::{
    collections::VecDeque,
    fs,
    sync::{Arc, Weak, atomic::Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    task::JoinSet,
    time::timeout,
};
use tokio_util::sync::CancellationToken;

// Only the owner exporting a new configuration may translate a label to
// a stable ID. Never resolve a reused name when a client reconnects.
pub(super) async fn resolve_binding(
    config: &std::path::Path,
    route: String,
    client_uid: u32,
    name: &super::SubscriptionName,
) -> Result<super::BindingId> {
    let request = Request::Subscriptions { route, client_uid };
    let lookup = async {
        let addr = phone_mcp_core::desktop::address(owner_uid(), config)?;
        let stream = std::os::unix::net::UnixStream::connect_addr(&addr)?;
        stream.set_nonblocking(true)?;
        let mut stream = UnixStream::from_std(stream)?;
        ensure!(
            stream.peer_cred()?.uid() == owner_uid(),
            "unexpected Gateway account"
        );
        let mut query = serde_json::to_vec(&request)?;
        query.push(b'\n');
        stream.write_all(&query).await?;
        let mut reply = Vec::new();
        BufReader::new(stream.take((MAX_REPLY + 1) as u64))
            .read_until(b'\n', &mut reply)
            .await?;
        ensure!(
            reply.last() == Some(&b'\n') && reply.len() <= MAX_REPLY,
            "invalid panel reply"
        );
        let list: phone_mcp_core::desktop::SubscriptionList = serde_json::from_slice(&reply)?;
        ensure!(list.valid(), "invalid binding list");
        Ok::<_, anyhow::Error>(list)
    };
    let list = timeout(Duration::from_secs(10), lookup)
        .await
        .context("Gateway timed out")?
        .context(
            "start the updated Gateway and connect the paired phone to resolve a binding name",
        )?;
    list.subscriptions
        .into_iter()
        .find(|s| s.name == name.as_str() && !s.paused)
        .map(|s| s.binding_id)
        .context("binding unavailable or paused for this identity")
}

pub(super) const PREFERENCE_PREFIX: &str = "prism-binding-v1 ";

type StdioState = tokio::sync::Mutex<crate::StdioSessionState>;

struct SessionInfo {
    stdio: OnceLock<Weak<StdioState>>,
    upstream: Weak<PqcMtlsClient>,
    client: OnceLock<Option<ClientFormat>>,
    binding: OnceLock<Option<BindingId>>,
}

fn client_family(name: &str) -> Option<ClientFormat> {
    if name.len() > 64 {
        return None;
    }
    match name.to_ascii_lowercase().as_str() {
        "codex" | "codex-cli" | "codex_cli_rs" | "codex-mcp-client" | "codex_client"
        | "codex-tui" => Some(ClientFormat::Codex),
        "antigravity" | "antigravity-cli" | "antigravity-client" | "agy" | "google-antigravity" => {
            Some(ClientFormat::Agy)
        }
        "claude" | "claude-code" | "claude-desktop" | "claude-ai" => Some(ClientFormat::Claude),
        "deepseek" | "dsh" => Some(ClientFormat::Dsh),
        "gemini" | "gemini-cli" | "gemini-cli-mcp-client" => Some(ClientFormat::Gemini),
        "cursor" | "cursor-vscode" => Some(ClientFormat::Cursor),
        "vs code" | "vscode" | "visual studio code" => Some(ClientFormat::VsCode),
        "opencode" | "opencode-mcp-client" => Some(ClientFormat::OpenCode),
        _ => None,
    }
}

fn session_grant(headers: &http::HeaderMap) -> Option<SessionGrant> {
    let mut values = headers.get_all("x-prism-mcp-grant").iter();
    let field = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    match field {
        "inactive" => Some(SessionGrant::Inactive),
        "until-disconnect" => Some(SessionGrant::UntilDisconnect),
        seconds => seconds
            .parse::<u32>()
            .ok()
            .filter(|n| (1..=28_800).contains(n) && n.to_string() == seconds)
            .map(SessionGrant::Seconds),
    }
}

// Other status probes can still be in flight when this one completes.
// Bind the result to the exact live upstream until the row is assembled.
struct GrantObservation {
    transport: zeroize::Zeroizing<[u8; 32]>,
    id: String,
    pending: bool,
    grant: Option<SessionGrant>,
}

impl GrantObservation {
    fn current(&self, token: &SessionInfo) -> Option<(bool, Option<SessionGrant>)> {
        let client = token.upstream.upgrade()?;
        let state = token.stdio.get()?.upgrade()?;
        let conn = client.conn.try_lock().ok()?;
        let active = conn.as_ref()?;
        if !matches!(&active.sender, crate::UpstreamSender::Http2(s) if !s.is_closed())
            || active.exporter_key.as_ref() != self.transport.as_ref()
            || state.try_lock().ok()?.session_id.as_ref() != Some(&self.id)
        {
            return None;
        }
        Some((self.pending, self.grant))
    }
}

// Probe only the already connected HTTP/2 sender. No dial, approval request,
// session recovery or signable action can result from opening the panel.
async fn on_phone(client: &PqcMtlsClient, token: &SessionInfo) -> Option<GrantObservation> {
    if !client.role.allows_act() {
        return None;
    }
    let state = token.stdio.get()?.upgrade()?;
    let id = state.try_lock().ok()?.session_id.clone()?;
    let (mut sender, transport) = {
        let conn = client.conn.try_lock().ok()?;
        let active = conn.as_ref()?;
        let crate::UpstreamSender::Http2(sender) = &active.sender else {
            return None;
        };
        (sender.clone(), active.exporter_key.clone())
    };
    let host = &client.config.server_name;
    let mut sid = http::HeaderValue::from_str(&id).ok()?;
    sid.set_sensitive(true);
    let request = http::Request::head(format!("https://{host}/internal/agent/approval"))
        .header(http::header::HOST, host)
        .header("mcp-session-id", sid)
        .body(http_body_util::Full::new(hyper::body::Bytes::new()))
        .ok()?;
    sender.ready().await.ok()?;
    let reply = sender.send_request(request).await.ok()?;
    if reply.status() != http::StatusCode::NO_CONTENT || sender.is_closed() {
        return None;
    }
    let pending = reply
        .headers()
        .get("x-prism-approval-pending")
        .is_some_and(|v| v == "1");
    Some(GrantObservation {
        transport,
        id,
        pending,
        grant: session_grant(reply.headers()),
    })
}

pub(crate) struct InFlight {
    session: Arc<SessionInfo>,
    started: Instant,
    action: ToolAction,
}

#[derive(Default)]
struct Local {
    tasks: Vec<Weak<InFlight>>,
    paused: bool,
    stop: CancellationToken,
    sessions: Vec<(ClientRole, Arc<SessionInfo>)>,
    activity: VecDeque<Activity>,
    checked: Option<Instant>,
    checking: bool,
    connection: Connection,
    issue: Option<ProbeIssue>,
    adb_link: Option<AdbLink>,
    using_lan: bool,
    lan_check: Option<(Instant, LanCheck)>,
}

impl Local {
    fn current(&self) -> Option<CurrentTask> {
        self.current_for(None)
    }

    fn current_for(&self, token: Option<&Arc<SessionInfo>>) -> Option<CurrentTask> {
        let mut outstanding = self
            .tasks
            .iter()
            .rev()
            .filter_map(Weak::upgrade)
            .filter(|task| token.is_none_or(|token| Arc::ptr_eq(token, &task.session)));
        let latest = outstanding.next()?;
        Some(CurrentTask {
            action: latest.action,
            seconds: latest.started.elapsed().as_secs(),
            concurrent: 1 + outstanding.count(),
        })
    }

    fn record(&mut self, event: Event) {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if self
            .activity
            .front()
            .is_some_and(|a| a.at == at && a.event == event)
        {
            return;
        }
        self.activity.push_front(Activity { at, event });
        self.activity.truncate(32);
    }
    fn disconnect(&mut self) {
        self.stop.cancel();
        self.lan_check = None;
        self.stop = CancellationToken::new();
        self.sessions.clear();
        self.tasks.clear();
    }
}

pub(crate) struct Control(Mutex<Local>);

pub(crate) struct Session<'a> {
    control: &'a Control,
    role: ClientRole,
    token: Arc<SessionInfo>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let mut local = self.control.0.lock();
        local
            .sessions
            .retain(|(_, token)| !Arc::ptr_eq(token, &self.token));
        local.record(if self.role.allows_act() {
            Event::ActClosed
        } else {
            Event::ReaderClosed
        });
    }
}

impl Control {
    pub fn new(paused: bool) -> Self {
        Self(Mutex::new(Local {
            paused,
            ..Default::default()
        }))
    }

    pub fn token(&self) -> Option<CancellationToken> {
        let local = self.0.lock();
        (!local.paused).then(|| local.stop.clone())
    }

    pub fn record(&self, event: Event) {
        self.0.lock().record(event)
    }

    pub(super) fn register(&self, role: ClientRole, upstream: Weak<PqcMtlsClient>) -> Session<'_> {
        let mut local = self.0.lock();
        let token = Arc::new(SessionInfo {
            stdio: OnceLock::new(),
            upstream,
            client: OnceLock::new(),
            binding: OnceLock::new(),
        });
        local.sessions.push((role, token.clone()));
        local.record(if role.allows_act() {
            Event::ActOpened
        } else {
            Event::ReaderOpened
        });
        Session {
            control: self,
            role,
            token,
        }
    }

    // Only the expanded client list triggers connection-specific probes.
    // Recheck membership after waiting so disconnects and replacement sockets
    // cannot inherit stale approval flags.
    async fn clients(&self) -> Vec<ConnectedClient> {
        let mut probes = JoinSet::new();
        {
            let local = self.0.lock();
            for (role, token) in &local.sessions {
                if role.allows_act()
                    && let Some(client) = token.upstream.upgrade()
                {
                    let token = token.clone();
                    probes.spawn(async move {
                        let status = timeout(Duration::from_millis(800), on_phone(&client, &token))
                            .await
                            .ok()
                            .flatten();
                        (token, status)
                    });
                }
            }
        }
        let mut observed = Vec::new();
        while let Some(result) = probes.join_next().await {
            if let Ok((token, Some(status))) = result {
                observed.push((token, status));
            }
        }
        let local = self.0.lock();
        local
            .sessions
            .iter()
            .map(|(role, token)| {
                let current = local.current_for(Some(token));
                let link = token.upstream.upgrade().map(|u| u.link_status());
                let (pending, grant) = observed
                    .iter()
                    .find(|(v, _)| Arc::ptr_eq(v, token))
                    .and_then(|(_, v)| v.current(token))
                    .unwrap_or_default();
                ConnectedClient {
                    link,
                    role: *role,
                    client: token.client.get().copied().flatten(),
                    binding: token.binding.get().cloned().flatten(),
                    current,
                    waiting: current.is_some() && pending,
                    grant,
                }
            })
            .collect()
    }
}

impl Session<'_> {
    pub(crate) fn attach(&self, state: &Arc<StdioState>) {
        let _ = self.token.stdio.set(Arc::downgrade(state));
    }

    pub(crate) fn preference(&self, line: &str) -> Result<bool> {
        if let Some(value) = line.strip_prefix(PREFERENCE_PREFIX) {
            ensure!(value.len() == 34, "invalid connector metadata");
            let binding = value.parse::<BindingId>().map_err(anyhow::Error::msg)?;
            ensure!(
                self.token.binding.set(Some(binding)).is_ok(),
                "unexpected connector metadata"
            );
            return Ok(true);
        }
        let _ = self.token.binding.set(None);
        Ok(false)
    }

    // Only fixed categories enter the bounded activity list. Never retain a
    // JSON body, free-form method, typed text, session ID or display content.
    pub(crate) fn request(&self, value: &serde_json::Value) -> Option<Arc<InFlight>> {
        if value["method"] == "initialize" {
            let family = value["params"]["clientInfo"]["name"]
                .as_str()
                .and_then(client_family);
            let _ = self.token.client.set(family);
        }
        if value["method"] != "tools/call" {
            return None;
        }
        let (action, event) = match value["params"]["name"].as_str()? {
            "claim_shared_messages" | "ack_shared_messages" => {
                (ToolAction::ConfirmProgress, Event::ProgressRequested)
            }
            "tap" => (ToolAction::Tap, Event::InputRequested),
            "swipe" => (ToolAction::Swipe, Event::InputRequested),
            "input_text" => (ToolAction::Type, Event::InputRequested),
            "press_key" => (ToolAction::Key, Event::InputRequested),
            "read_scroll_feed" => (ToolAction::Scroll, Event::InputRequested),
            "batch" => (ToolAction::Batch, Event::InputRequested),
            "get_screen_tree" | "get_screen_image" => {
                (ToolAction::ReadScreen, Event::ReadRequested)
            }
            "list_shared_conversations"
            | "read_shared_messages"
            | "list_message_subscriptions"
            | "pull_shared_messages" => (ToolAction::ReadMessages, Event::ReadRequested),
            "wait_for" => (ToolAction::WaitFor, Event::ReadRequested),
            "manage_virtual_display" => (ToolAction::Display, Event::DisplayRequested),
            "handoff" => (ToolAction::Handoff, Event::DisplayRequested),
            "launch_app" => (ToolAction::Launch, Event::LaunchRequested),
            _ => return None,
        };
        let task = Arc::new(InFlight {
            session: self.token.clone(),
            started: Instant::now(),
            action,
        });
        let mut local = self.control.0.lock();
        if !local
            .sessions
            .iter()
            .any(|(_, token)| Arc::ptr_eq(token, &self.token))
        {
            return None;
        }
        local.record(event);
        local.tasks.retain(|w| w.strong_count() > 0);
        local.tasks.push(Arc::downgrade(&task));
        Some(task)
    }
}

impl Route {
    fn set_paused(&self, paused: bool) -> Outcome {
        let mut local = self.control.0.lock();
        let marker = self.profile.path.with_file_name("desktop-paused");
        if paused {
            local.paused = true;
            local.disconnect();
            local.record(Event::Paused);
            if write_secret_file(&marker, b"paused\n").is_err() {
                return Outcome::StorageFailure;
            }
        } else {
            if let Err(e) = fs::remove_file(&marker)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Outcome::StorageFailure;
            }
            local.paused = false;
            local.record(Event::Resumed);
        }
        Outcome::Ok
    }

    async fn overview(&self) -> RouteInfo {
        let profile = &self.profile;
        let (viewer, viewer_report) = self
            .preview
            .get()
            .and_then(Option::as_ref)
            .map_or((false, None), |manager| manager.viewer_status());
        let mut ro = 0;
        let mut act = 0;
        let cfg = &profile.config;
        let expires_at = std::iter::once(&cfg.readonly_cert_path)
            .chain(
                cfg.act_cert_path
                    .iter()
                    .filter(|_| profile.access.allows_act() || profile.auto_renew),
            )
            .map(|p| {
                fs::read(p)
                    .ok()
                    .and_then(|pem| certificate_expiry(&pem).ok())
            })
            .collect::<Option<Vec<_>>>()
            .and_then(|dates| dates.into_iter().min());
        let local = self.control.0.lock();
        for (role, _) in &local.sessions {
            if role.allows_act() {
                act += 1;
            } else {
                ro += 1;
            }
        }
        RouteInfo {
            name: profile.name.clone(),
            client_uid: profile.uid,
            act: profile.access.allows_act(),
            adb: profile.forward.is_some(),
            lan_discovery: profile.discovery.as_ref().is_some_and(|d| d.automatic()),
            has_lan_fallback: profile.discovery.as_ref().is_some_and(|d| d.has_fallback()),
            lan_check: profile.discovery.as_ref().map(|_| {
                local
                    .lan_check
                    .filter(|(at, _)| at.elapsed() < Duration::from_secs(60))
                    .map(|(_, result)| result)
                    .unwrap_or_default()
            }),
            using_lan: local.using_lan,
            adb_link: local.adb_link,
            issue: local.issue,
            auto_renew: profile.auto_renew,
            expires_at,
            renewal_pending: profile
                .path
                .with_file_name("pki")
                .join("renewal.pending")
                .exists(),
            paused: local.paused,
            readers: ro,
            controllers: act,
            viewer,
            viewer_report,
            usb_preferred: profile.forward.as_ref().is_some_and(|f| f.usb_preferred()),
            links: local
                .sessions
                .iter()
                .filter_map(|(role, s)| Some((*role, s.upstream.upgrade()?.link_status())))
                .collect(),
            auto_preview: self.auto_preview.load(Ordering::Acquire),
            can_set_auto_preview: profile.access.allows_act() && self.preview_override.is_none(),
            checking: local.checking,
            connection: local.connection.clone(),
            current: local.current(),
            events: local.activity.iter().copied().collect(),
        }
    }

    async fn show_display(self: &Arc<Self>) -> Result<bool> {
        let _lease = self.renewal.try_read()?;
        let id = {
            let local = self.control.0.lock();
            let Connection::Online(phone) = &local.connection else {
                return Ok(false);
            };
            use phone_mcp_core::config::{AgentApproval, DisplayAccess};
            if phone.viewer_access.map_or_else(
                || {
                    phone.approval == Some(AgentApproval::ReadOnly)
                        || phone
                            .display_access
                            .is_some_and(|a| a != DisplayAccess::Control)
                },
                |v| v == DisplayAccess::Off,
            ) {
                return Ok(false);
            }
            let Some(display) = phone.displays.first() else {
                return Ok(false);
            };
            display.id
        };
        let client = Arc::new(PqcMtlsClient::new(
            self.profile.config.clone(),
            ClientRole::Act,
            false,
        )?);
        let Some(manager) = self.viewer(&client).await else {
            return Ok(false);
        };
        let opened = manager.open_from_panel(id).await;
        if opened {
            self.control.record(Event::ViewerOpened);
        }
        Ok(opened)
    }

    fn check_lan(self: &Arc<Self>, work: &mut JoinSet<()>, uid: u32) -> Outcome {
        let Some(discovery) = self.profile.discovery.clone() else {
            return Outcome::Unavailable;
        };
        let mut local = self.control.0.lock();
        if uid != self.profile.uid || local.paused {
            return Outcome::Unavailable;
        }
        if matches!(local.lan_check, Some((_, LanCheck::Checking))) {
            return Outcome::Ok;
        }
        local.lan_check = Some((Instant::now(), LanCheck::Checking));
        let stop = local.stop.clone();
        let route = self.clone();
        work.spawn(async move {
            let check = async {
                let Ok(_lease) = route.renewal.try_read() else {
                    return LanCheck::Busy;
                };
                discovery.check(&route.profile.config).await
            };
            let result = tokio::select! {
                biased;
                _ = stop.cancelled() => return,
                status = timeout(Duration::from_secs(8), check) => status.unwrap_or(LanCheck::Unreachable),
            };
            let mut local = route.control.0.lock();
            if !stop.is_cancelled() {
                local.lan_check = Some((Instant::now(), result));
            }
        });
        Outcome::Ok
    }

    fn schedule(self: &Arc<Self>, work: &mut JoinSet<()>, force: bool) {
        let mut local = self.control.0.lock();
        let interval = if local.current().is_some()
            || matches!(&local.connection, Connection::Online(phone) if phone.approval_pending || phone.displays.iter().any(|v| v.human_active))
        {
            2
        } else {
            8
        };
        if local.checking
            || (!force
                && local
                    .checked
                    .is_some_and(|last| last.elapsed() < Duration::from_secs(interval)))
        {
            return;
        }
        local.checking = true;
        if local
            .checked
            .is_some_and(|last| last.elapsed() > Duration::from_secs(30))
        {
            local.connection = Connection::Pending;
            local.issue = None;
            local.adb_link = None;
            local.using_lan = false;
        }
        let route = self.clone();
        work.spawn(async move {
            let result = timeout(Duration::from_secs(16), observe::probe(&route))
                .await
                .unwrap_or(Err(ProbeIssue::Timeout));
            let mut local = route.control.0.lock();
            local.issue = result.as_ref().err().copied();
            local.using_lan = result.as_ref().is_ok_and(|probe| probe.lan);
            local.adb_link = result.as_ref().ok().and_then(|probe| probe.adb_link);
            let connection = match result {
                Ok(probe) => Connection::Online(probe.phone),
                Err(_) => Connection::Offline,
            };
            if std::mem::discriminant(&local.connection) != std::mem::discriminant(&connection) {
                local.record(if matches!(connection, Connection::Online(_)) {
                    Event::Online
                } else {
                    Event::Offline
                });
            }
            local.connection = connection;
            local.checked = Some(Instant::now());
            local.checking = false;
        });
    }
}

async fn apply(routes: &[Arc<Route>], req: Request, work: &mut JoinSet<()>) -> Outcome {
    let name = match &req {
        Request::Snapshot => {
            for route in routes {
                route.schedule(work, false);
            }
            return Outcome::Ok;
        }
        Request::Subscriptions { .. } | Request::Clients { .. } => return Outcome::Unavailable,
        Request::PauseAll => {
            let mut outcome = Outcome::Ok;
            for route in routes {
                if route.set_paused(true) != Outcome::Ok {
                    outcome = Outcome::StorageFailure;
                }
            }
            return outcome;
        }
        Request::Refresh { route }
        | Request::CheckLan { route, .. }
        | Request::Disconnect { route }
        | Request::Pause { route }
        | Request::Resume { route }
        | Request::OpenViewer { route }
        | Request::SetAutoPreview { route, .. }
        | Request::CloseViewer { route } => route,
    };
    let Some(route) = routes.iter().find(|r| r.profile.name == *name) else {
        return Outcome::UnknownRoute;
    };
    match req {
        Request::Refresh { .. } => route.schedule(work, true),
        Request::CheckLan { client_uid, .. } => return route.check_lan(work, client_uid),
        Request::Pause { .. } => return route.set_paused(true),
        Request::Resume { .. } => return route.set_paused(false),
        Request::Disconnect { .. } => {
            let mut local = route.control.0.lock();
            local.disconnect();
            local.record(Event::Disconnected);
        }
        Request::SetAutoPreview { enabled, .. } => {
            if !route.profile.access.allows_act() {
                return Outcome::ReadOnly;
            }
            if route.preview_override.is_some() {
                return Outcome::Unavailable;
            }
            if config::editor::set_auto_preview(&route.profile, enabled).is_err() {
                return Outcome::StorageFailure;
            }
            let changed = route.auto_preview.swap(enabled, Ordering::AcqRel) != enabled;
            if changed
                && enabled
                && route.control.token().is_some()
                && let Some(Some(manager)) = route.preview.get()
            {
                manager.open_if_ready().await;
            }
        }
        Request::OpenViewer { .. } => {
            if !route.profile.access.allows_act() {
                return Outcome::ReadOnly;
            }
            if !route.show_display().await.unwrap_or(false) {
                return Outcome::ViewerUnavailable;
            }
        }
        Request::CloseViewer { .. } => {
            if let Some(Some(viewer)) = route.preview.get() {
                viewer.close_from_panel();
                route.control.record(Event::ViewerClosed);
            }
        }
        _ => unreachable!(),
    }
    Outcome::Ok
}

async fn receive(socket: &mut UnixStream) -> Result<Request> {
    let mut line = Vec::new();
    BufReader::new(socket.take(MAX_COMMAND + 1))
        .read_until(b'\n', &mut line)
        .await?;
    ensure!(
        line.len() as u64 <= MAX_COMMAND && line.last() == Some(&b'\n'),
        "invalid control frame"
    );
    Ok(serde_json::from_slice(&line)?)
}

// One bounded frame per socket, no secrets or paths from the caller. Serialize
// owner decisions, while status probes run concurrently off the control loop.
pub(super) async fn serve(listener: UnixListener, routes: Vec<Arc<Route>>) -> Result<()> {
    let mut probes = JoinSet::new();
    let lookups = Arc::new(tokio::sync::Semaphore::new(4));
    loop {
        tokio::select! {
            Some(_) = probes.join_next()=>{}
            accepted=listener.accept()=>{
                let (mut socket,_)=accepted?;
                if !socket.peer_cred().is_ok_and(|p|p.uid()==owner_uid()) {continue;}
                let Ok(Ok(request))=timeout(Duration::from_secs(1),receive(&mut socket)).await else {continue};
                if let Request::Subscriptions { route, client_uid } | Request::Clients {route,client_uid} = &request {
                    let clients=matches!(request,Request::Clients{..});
                    let Some(target) = routes.iter().find(|r| r.profile.name == *route && r.profile.uid == *client_uid).cloned() else {continue};
                    let Some(stop) = target.control.token() else {continue};
                    let Ok(slot) = lookups.clone().try_acquire_owned() else {continue};
                    // No blocking of pause, disconnect or ordinary snapshots while a phone is offline.
                    probes.spawn(async move {
                        let _slot = slot;
                        let work = async {
                            let encoded=if clients {
                                serde_json::to_vec(&target.control.clients().await)
                            } else {
                                let Ok(list) = observe::subscriptions(&target).await else { return };
                                serde_json::to_vec(&list)
                            };
                            let Ok(mut bytes) = encoded else { return };
                            if bytes.len() < MAX_REPLY && !stop.is_cancelled() {
                                bytes.push(b'\n');
                                let _ = socket.write_all(&bytes).await;
                            }
                        };
                        tokio::select! { biased;
                            _ = stop.cancelled() => {}
                            _ = timeout(Duration::from_secs(8), work) => {}
                        }
                    });
                    continue;
                }
                let outcome=apply(&routes, request,&mut probes).await;
                let mut data=Vec::with_capacity(routes.len());
                for route in &routes {data.push(route.overview().await);}
                let mut reply=serde_json::to_vec(&Snapshot{routes:data,outcome})?;
                if reply.len()<=MAX_REPLY {
                    reply.push(b'\n');
                    let _=timeout(Duration::from_secs(1),socket.write_all(&reply)).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn grant_header_keeps_unknown_and_inactive_separate() {
        let mut h = http::HeaderMap::new();
        assert_eq!(session_grant(&h), None);
        for (raw, expected) in [
            ("inactive", Some(SessionGrant::Inactive)),
            ("until-disconnect", Some(SessionGrant::UntilDisconnect)),
            ("28800", Some(SessionGrant::Seconds(28800))),
            ("0", None),
            ("28801", None),
            ("001", None),
            ("untrusted", None),
        ] {
            h.insert("x-prism-mcp-grant", raw.parse().unwrap());
            assert_eq!(session_grant(&h), expected);
        }
        h.append("x-prism-mcp-grant", "inactive".parse().unwrap());
        assert!(session_grant(&h).is_none());
    }

    #[test]
    fn agy_reports_antigravity_client_on_initialize() {
        assert_eq!(client_family("antigravity-client"), Some(ClientFormat::Agy));
        assert_eq!(client_family("antigravity-client-custom"), None);
    }

    #[tokio::test]
    async fn client_details_are_connection_local_and_drop_arbitrary_labels() {
        let control = Control::new(false);
        let act = control.register(ClientRole::Act, Weak::new());
        let reader = control.register(ClientRole::Readonly, Weak::new());
        let init =
            |name| serde_json::json!({"method":"initialize","params":{"clientInfo":{"name":name}}});
        let metadata = "prism-binding-v1 b:11111111111111111111111111111111";
        assert!(act.preference("prism-binding-v1 private").is_err());
        assert!(act.preference(metadata).unwrap());
        assert!(act.preference(metadata).is_err());
        assert!(!reader.preference("{}").unwrap());
        assert!(reader.preference(metadata).is_err());
        act.request(&init("codex-mcp-client"));
        reader.request(&init("private-label"));
        reader.request(&init("agy"));
        let call=act.request(&serde_json::json!({"method":"tools/call","params":{"name":"ack_shared_messages","arguments":{"receipt":"private-data"}}})).unwrap();
        let rows = control.clients().await;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].client, Some(ClientFormat::Codex));
        assert_eq!(
            rows[0].binding.as_ref().unwrap().as_str(),
            &metadata[PREFERENCE_PREFIX.len()..]
        );
        assert_eq!(rows[0].current.unwrap().action, ToolAction::ConfirmProgress);
        assert!(rows[1].client.is_none() && rows[1].current.is_none() && rows[1].binding.is_none());
        assert!(!rows.iter().any(|row| row.waiting));
        assert!(!serde_json::to_string(&rows).unwrap().contains("private"));
        drop(call);
        drop(act);
        assert_eq!(control.clients().await, rows[1..]);
        control.0.lock().disconnect();
        assert!(control.clients().await.is_empty());
    }

    #[test]
    fn correlated_result_releases_only_its_panel_task_before_sse_eof() {
        use serde_json::json;
        let control = Control::new(false);
        let session = control.register(ClientRole::Act, Weak::new());
        let start = |id, name| crate::PendingReply {
            id: Some(json!(id)),
            task: session.request(&json!({"id":id,"method":"tools/call","params":{"name":name}})),
        };
        let mut waiting = start(1, "wait_for");
        let mut call = start(2, "tap");
        call.observe(&json!({"id":1,"result":{}}));
        call.observe(&json!({"id":2,"method":"elicitation/create"}));
        assert_eq!(control.0.lock().current().unwrap().concurrent, 2);
        call.observe(&json!({"id":2,"result":{}}));
        let remaining = control.0.lock().current().unwrap();
        assert_eq!(remaining.concurrent, 1);
        assert_eq!(remaining.action, ToolAction::WaitFor);
        waiting.observe(&json!({"id":1,"error":{"code":-32000}}));
        assert!(control.0.lock().current().is_none());
    }

    #[test]
    fn inflight_follows_the_lifetime_of_each_call_and_excludes_parameters() {
        let control = Control::new(false);
        let session = control.register(ClientRole::Act, Weak::new());
        let call = |name| {
            session.request(&serde_json::json!({"method":"tools/call", "params":{"name":name,"arguments":{"text":"private"}}}))
        };
        let first = call("wait_for").unwrap();
        let next = call("input_text").unwrap();
        assert!(call("unknown").is_none());
        let current = control.0.lock().current().unwrap();
        assert_eq!(current.action, ToolAction::Type);
        assert_eq!(current.concurrent, 2);
        assert!(!serde_json::to_string(&current).unwrap().contains("private"));
        drop(next);
        assert_eq!(
            control.0.lock().current().unwrap().action,
            ToolAction::WaitFor
        );
        control.0.lock().disconnect();
        assert!(control.0.lock().current().is_none());
        drop(first);
    }
}
