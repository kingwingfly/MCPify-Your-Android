//! Desktop-only control plane. No TCP listener, phone credentials, arbitrary
//! MCP calls or user-provided executable paths are exposed here.
use super::{
    BiometricGate, ClientRole, PqcMtlsClient, Route, UnixListener, UnixStream, config, observe,
    owner_uid,
};
use anyhow::{Result, ensure};
use parking_lot::Mutex;
use phone_mcp_core::{
    desktop::{
        Activity, Connection, CurrentTask, Event, MAX_COMMAND, MAX_REPLY, Outcome, Request,
        RouteInfo, Snapshot, ToolAction,
    },
    enrollment::certificate_expiry,
    pqc::write_secret_file,
};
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

pub(crate) struct InFlight {
    started: Instant,
    action: ToolAction,
}

#[derive(Default)]
struct Local {
    tasks: Vec<Weak<InFlight>>,
    paused: bool,
    stop: CancellationToken,
    sessions: Vec<(ClientRole, Weak<BiometricGate>)>,
    activity: VecDeque<Activity>,
    checked: Option<Instant>,
    checking: bool,
    connection: Connection,
}

impl Local {
    fn current(&self) -> Option<CurrentTask> {
        let mut outstanding = self.tasks.iter().rev().filter_map(Weak::upgrade);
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
        self.stop = CancellationToken::new();
        self.sessions.clear();
        self.tasks.clear();
    }
}

pub(crate) struct Control(Mutex<Local>);

pub(super) struct Session<'a> {
    control: &'a Control,
    role: ClientRole,
    gate: Weak<BiometricGate>,
}

impl Drop for Session<'_> {
    fn drop(&mut self) {
        let mut local = self.control.0.lock();
        local.sessions.retain(|(_, gate)| !gate.ptr_eq(&self.gate));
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

    pub(super) fn register(&self, role: ClientRole, gate: &Arc<BiometricGate>) -> Session<'_> {
        let mut local = self.0.lock();
        let gate = Arc::downgrade(gate);
        local.sessions.push((role, gate.clone()));
        local.record(if role.allows_act() {
            Event::ActOpened
        } else {
            Event::ReaderOpened
        });
        Session {
            control: self,
            role,
            gate,
        }
    }

    // Only fixed categories enter the bounded activity list. Never retain a
    // JSON body, free-form method, typed text, session ID or display content.
    pub(crate) fn request(&self, value: &serde_json::Value) -> Option<Arc<InFlight>> {
        if value["method"] != "tools/call" {
            return None;
        }
        let (action, event) = match value["params"]["name"].as_str()? {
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
            started: Instant::now(),
            action,
        });
        let mut local = self.0.lock();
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
        let viewer = match self.preview.get() {
            Some(Some(manager)) => manager.is_viewer_running().await,
            _ => false,
        };
        let mut ro = 0;
        let mut act = 0;
        let mut authorized = 0;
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
        for (role, gate) in &local.sessions {
            if role.allows_act() {
                act += 1;
                if gate.upgrade().is_some_and(|g| g.is_unlocked()) {
                    authorized += 1;
                }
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
            using_lan: matches!(local.connection, Connection::Online(_))
                && profile
                    .discovery
                    .as_ref()
                    .and_then(|d| d.active())
                    .is_some_and(|a| !a.ip().is_loopback()),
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
            authorized,
            viewer,
            auto_preview: self.auto_preview.load(Ordering::Acquire),
            can_set_auto_preview: profile.access.allows_act() && self.preview_override.is_none(),
            checking: local.checking,
            connection: local.connection.clone(),
            current: local.current(),
            events: local.activity.iter().copied().collect(),
        }
    }

    async fn show_display(&self) -> Result<bool> {
        let _lease = self.renewal.try_read()?;
        let id = {
            let local = self.control.0.lock();
            let Connection::Online(phone) = &local.connection else {
                return Ok(false);
            };
            if phone.approval == Some(phone_mcp_core::config::AgentApproval::ReadOnly) {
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
            Arc::new(BiometricGate::new(true, Duration::ZERO)),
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
        }
        let route = self.clone();
        work.spawn(async move {
            let connection = match timeout(Duration::from_secs(16), observe::probe(&route)).await {
                Ok(Ok(phone)) => Connection::Online(phone),
                _ => Connection::Offline,
            };
            let mut local = route.control.0.lock();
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
        Request::Subscriptions { .. } => return Outcome::Unavailable,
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
                if let Request::Subscriptions { route, client_uid } = &request {
                    let Some(target) = routes.iter().find(|r| r.profile.name == *route && r.profile.uid == *client_uid).cloned() else {continue};
                    let Some(stop) = target.control.token() else {continue};
                    let Ok(slot) = lookups.clone().try_acquire_owned() else {continue};
                    // No blocking of pause, disconnect or ordinary snapshots while a phone is offline.
                    probes.spawn(async move {
                        let _slot = slot;
                        let work = async {
                            let Ok(list) = observe::subscriptions(&target).await else { return };
                            let Ok(mut bytes) = serde_json::to_vec(&list) else { return };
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
    fn inflight_follows_the_lifetime_of_each_call_and_excludes_parameters() {
        let control = Control::new(false);
        let call = |name| {
            control.request(&serde_json::json!({"method":"tools/call", "params":{"name":name,"arguments":{"text":"private"}}}))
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
