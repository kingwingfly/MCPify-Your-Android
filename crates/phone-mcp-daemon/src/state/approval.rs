// Verified Manager decisions. Every request lives only as long as its waiting
// operation. A decision cannot be carried to another connection or operation.
use super::{ActCommit, DaemonState, now_epoch_ms};
use crate::actuation::VdTarget;
use crate::storage::approval_history::{Action, Entry, GrantDuration, Lifetime, Outcome, Source};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use phone_mcp_core::{
    config::DisplayAccess,
    permissions::{Action as Capability, Rule},
};
use phone_mcp_core::{
    config::{AgentApproval, AllowedClientEntry, AllowedClients, ModePaths},
    ipc::IpcMessage,
    pqc::{hex_encode, parse_sha384_hex, random_bytes, sha384},
    types::{ClientRole, RuntimeMode},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

mod preview;
mod temporary;
pub(super) use temporary::TemporaryApps;

const DECISION_TIMEOUT: Duration = Duration::from_secs(55);
// The first choice is also the compatibility default for older Managers.
const GRANT_CHOICES: &[GrantDuration] = &[
    GrantDuration::Minutes(10),
    GrantDuration::Minutes(30),
    GrantDuration::Minutes(60),
    GrantDuration::Minutes(120),
    GrantDuration::Minutes(240),
    GrantDuration::Minutes(480),
    GrantDuration::UntilDisconnect,
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Session {
    Mcp([u8; 48]),
    Viewer,
}

#[derive(Clone, PartialEq, Eq)]
enum Scope {
    Pool,
    App(String),
    TemporaryApp(String, Vec<Capability>),
    UnidentifiedTap(String, u32, VdTarget),
    Progress(String),
}

/// Resource names are derived from live phone state, never the requested tool name.
#[derive(Clone, Copy)]
pub(crate) enum Target<'a> {
    Pool,
    App(&'a str, Capability, bool),
    UnidentifiedTap(&'a str, u32, &'a VdTarget),
    Progress(&'a str),
    Help(&'a str),
    Drag(&'a str),
}

struct Grant {
    // Random per grant. Discarded with it, never a session or a pin.
    ticket: [u8; 16],
    created_ms: i64,
    reason: Arc<Mutex<Option<Lifetime>>>,
    scope: Scope,
    transport: std::sync::Weak<Mutex<ConnectionUse>>,
    pin: String,
    stop: CancellationToken,
    session: Session,
    until: Option<Instant>,
    policy: CancellationToken,
}

impl Grant {
    // One row per actual TLS transport, even for multiplexed grants. A
    // scope added or expired after review invalidates the owner's handle.
    fn connections(
        grants: &[std::sync::Weak<Self>],
        now: Instant,
        state: &DaemonState,
    ) -> Vec<Vec<Arc<Self>>> {
        let mut groups = Vec::<Vec<Arc<Self>>>::new();
        for grant in grants
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .filter(|g| g.live(now, state))
        {
            if let Some(group) = groups
                .iter_mut()
                .find(|group| group[0].transport.ptr_eq(&grant.transport))
            {
                group.push(grant);
            } else {
                groups.push(vec![grant]);
            }
        }
        groups
    }

    fn handle(group: &[Arc<Self>]) -> String {
        let tickets: Vec<_> = group.iter().flat_map(|grant| grant.ticket).collect();
        hex_encode(&sha384(&tickets)[..16])
    }

    fn live(&self, now: Instant, state: &DaemonState) -> bool {
        !self.stop.is_cancelled()
            && !self.policy.is_cancelled()
            && self.until.is_none_or(|t| t > now)
            && match &self.scope {
                // Replacing a display, app or layout, or even a completed
                // human takeover invalidates this separate grant.
                Scope::UnidentifiedTap(_, id, target) => {
                    state
                        .input_view(*id, |vd| VdTarget::from(vd) == *target)
                        .ok()
                        == Some(Some(true))
                }
                _ => true,
            }
    }
}

enum Verdict {
    Denied,
    Once,
    Session {
        duration: GrantDuration,
        until: Option<Instant>,
        actions: Option<Vec<Capability>>,
    },
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ConnectionUse {
    #[default]
    Fresh,
    Ordinary,
    AuthenticatingRenewal,
    Renewing,
}

/// Created once per authenticated TCP connection. The MCP router survives
/// reconnects, so grants must never live in the router or be keyed by name.
#[derive(Clone)]
pub(crate) struct ConnectionPermit {
    pub stop: CancellationToken,
    pub(super) client: Option<Arc<AllowedClientEntry>>,
    usage: Arc<Mutex<ConnectionUse>>,
    reason: Arc<Mutex<Option<Lifetime>>>,
    mcp_grant: Arc<AsyncMutex<Vec<Arc<Grant>>>>,
    viewer_grant: Arc<AsyncMutex<Vec<Arc<Grant>>>>,
    // Request-local, never shared through the connection's grant vectors.
    tap: Option<Arc<preview::Tap>>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Operation {
    AppAccess {
        package: String,
        actions: Vec<Capability>,
        reason: String,
        quick_allow: bool,
    },
    UnidentifiedTapSession {
        package: String,
        display_id: u32,
        #[serde(skip)]
        changed: tokio::sync::watch::Receiver<()>,
    },
    Session {
        tool: String,
        package: Option<String>,
    },
    Viewer {
        package: Option<String>,
    },
    Once {
        tool: String,
        package: Option<String>,
        viewer: bool,
    },
    Tap {
        package: String,
        display_id: u32,
        x: u32,
        y: u32,
        keyword: Option<String>,
        long_press_ms: Option<u32>,
    },
    DoubleTap {
        package: String,
        display_id: u32,
        x: u32,
        y: u32,
        keyword: Option<String>,
    },
    Swipe {
        package: String,
        display_id: u32,
        duration_ms: u32,
        points: usize,
        hold_ms: u32,
    },
    Input {
        package: String,
        display_id: u32,
        submit: bool,
        clear_first: bool,
        characters: usize,
    },
}

impl Operation {
    fn is_session(&self) -> bool {
        matches!(
            self,
            Self::Session { .. }
                | Self::Viewer { .. }
                | Self::AppAccess { .. }
                | Self::UnidentifiedTapSession { .. }
        )
    }

    fn display(&self) -> Option<u32> {
        match self {
            Self::Session { .. }
            | Self::Viewer { .. }
            | Self::AppAccess { .. }
            | Self::Once { .. } => None,
            Self::UnidentifiedTapSession { display_id, .. }
            | Self::Tap { display_id, .. }
            | Self::DoubleTap { display_id, .. }
            | Self::Swipe { display_id, .. }
            | Self::Input { display_id, .. } => Some(*display_id),
        }
    }
    fn allow_once(&self) -> bool {
        use crate::actuation::CHAT_PACKAGES;
        match self {
            Self::Tap {
                package,
                display_id,
                long_press_ms: None,
                keyword: Some(keyword),
                ..
            } => {
                *display_id > 0
                    && CHAT_PACKAGES.contains(&package.as_str())
                    && matches!(
                        keyword.to_ascii_lowercase().as_str(),
                        "send" | "reply" | "发送" | "回复"
                    )
            }
            Self::Input {
                package,
                display_id,
                submit: true,
                characters: 1..=4096,
                ..
            } => *display_id > 0 && CHAT_PACKAGES.contains(&package.as_str()),
            _ => false,
        }
    }
}

struct Pending {
    client: Arc<AllowedClientEntry>,
    operation: Operation,
    tap: Option<Arc<preview::Tap>>,
    // Only for the owner to review this exact operation on its original connection.
    temporary_apps: Option<TemporaryApps>,
    previewed: Option<[u8; 48]>,
    expires: Instant,
    response: oneshot::Sender<(Verdict, Option<Source>)>,
}

#[derive(Default)]
pub(super) struct Queue {
    pending: Mutex<BTreeMap<String, Pending>>,
    app_requests: Mutex<BTreeMap<String, Instant>>,
    // ADB enrollment is reviewed separately. It must never appear in an
    // agent's operations, authorization history or connection status.
    pairing_pending: AtomicBool,
    // The TLS connection owns each grant. The Manager can count or retire
    // live grants but must never extend their lifetime or see session IDs.
    grants: Mutex<Vec<std::sync::Weak<Grant>>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    request: String,
    sha384: String,
    allow: bool,
    #[serde(default)]
    notification_once: bool,
    source: Option<Source>,
    duration: Option<GrantDuration>,
    actions: Option<Vec<Capability>>,
}

impl Decision {
    // Only the signed Manager chooses a lifetime. An omitted duration keeps
    // older Manager builds on ten minutes; zero never means unlimited.
    fn verdict(&self, operation: &Operation) -> Result<Verdict> {
        if self.allow && matches!(operation, Operation::UnidentifiedTapSession { .. }) {
            ensure!(self.source == Some(Source::Manager), "APPROVAL_MISMATCH");
        }
        ensure!(
            !self.notification_once || (self.allow && operation.allow_once()),
            "APPROVAL_MISMATCH"
        );
        let actions = match operation {
            Operation::AppAccess {
                actions,
                quick_allow,
                ..
            } if self.allow => {
                match self.source {
                    Some(Source::Manager) if self.actions.is_some() => {}
                    Some(Source::Notification)
                        if *quick_allow
                            && self.actions.is_none()
                            && self.duration.is_none_or(|d| d == GRANT_CHOICES[0]) => {}
                    _ => anyhow::bail!("APPROVAL_MISMATCH"),
                }
                let selected = self.actions.as_ref().unwrap_or(actions);
                ensure!(
                    temporary::valid_actions(selected)
                        && selected.iter().all(|a| actions.contains(a)),
                    "APPROVAL_MISMATCH"
                );
                Some(selected.clone())
            }
            _ => {
                ensure!(self.actions.is_none(), "APPROVAL_MISMATCH");
                None
            }
        };
        if !self.allow || !operation.is_session() {
            ensure!(self.duration.is_none(), "APPROVAL_MISMATCH");
            return Ok(if self.allow {
                Verdict::Once
            } else {
                Verdict::Denied
            });
        }
        let duration = self.duration.unwrap_or(GRANT_CHOICES[0]);
        ensure!(GRANT_CHOICES.contains(&duration), "INVALID_GRANT_DURATION");
        let until = match duration {
            GrantDuration::Minutes(minutes) => {
                Some(Instant::now() + Duration::from_secs(u64::from(minutes) * 60))
            }
            GrantDuration::UntilDisconnect => None,
        };
        Ok(Verdict::Session {
            duration,
            until,
            actions,
        })
    }
}

pub(super) fn current(paths: &ModePaths, client: &AllowedClientEntry) -> Result<()> {
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        client.role == ClientRole::Act
            && clients.find_by_sha384(&parse_sha384_hex(&client.sha384)?) == Some(client),
        "AGENT_AUTHORIZATION_CHANGED"
    );
    Ok(())
}

impl Queue {
    fn resolve_locked(
        &self,
        paths: &ModePaths,
        answer: Decision,
        checked_frame: Option<[u8; 48]>,
    ) -> Result<()> {
        let mut pending = self.pending.lock();
        let request = pending.get(&answer.request).context("APPROVAL_EXPIRED")?;
        ensure!(request.client.sha384 == answer.sha384, "APPROVAL_MISMATCH");
        current(paths, &request.client)?;
        ensure!(Instant::now() < request.expires, "APPROVAL_EXPIRED");
        let verdict = answer.verdict(&request.operation)?;
        // A preview may have completed between the asynchronous checks and
        // this lock. No affirmative decision can skip its frame check.
        ensure!(
            !answer.allow || request.previewed == checked_frame,
            "PREVIEW_CHANGED"
        );
        let request = pending
            .remove(&answer.request)
            .context("APPROVAL_EXPIRED")?;
        request
            .response
            .send((verdict, answer.source))
            .map_err(|_| anyhow::anyhow!("APPROVAL_EXPIRED"))
    }
}

struct Waiting<'a> {
    state: &'a DaemonState,
    request: String,
    client: &'a AllowedClientEntry,
    action: Option<Action>,
    outcome: Outcome,
    source: Option<Source>,
    marker: Option<Arc<()>>,
    duration: Option<GrantDuration>,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.state.approvals.pending.lock().remove(&self.request);
        // The future can be dropped on disconnect, pause, or MCP cancellation.
        // Record once, before publishing the new queue to the Manager.
        if let Some(action) = self.action.take() {
            self.state.store.record_approval(Entry {
                name: self.client.label.clone(),
                fingerprint: self.client.sha384.chars().take(12).collect(),
                at_ms: now_epoch_ms(),
                action,
                outcome: self.outcome,
                duration: self.duration,
                source: self.source,
                lifetime: self.marker.as_ref().map(|_| Lifetime::Active),
                marker: self.marker.take(),
            });
        }
        self.state.approvals_changed();
    }
}

impl DaemonState {
    pub(super) fn temporary_grants(&self, pin: &str) -> serde_json::Value {
        let now = Instant::now();
        let mut mcp = 0;
        let mut seen = Vec::new();
        let mut connections = std::collections::HashSet::new();
        let mut viewer = 0;
        let mut longest = Some(0);
        for grant in self
            .approvals
            .grants
            .lock()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
        {
            if grant.pin != pin || !grant.live(now, self) {
                continue;
            }
            connections.insert(grant.transport.as_ptr());
            let key = (grant.transport.as_ptr(), grant.session);
            if !seen.contains(&key) {
                seen.push(key);
                match grant.session {
                    Session::Mcp(_) => mcp += 1,
                    Session::Viewer => viewer += 1,
                }
            }
            longest = longest
                .zip(grant.until)
                .map(|(n, t)| n.max((t - now).as_secs().max(1)));
        }
        serde_json::json!({"mcp":mcp, "viewer":viewer, "connections":connections.len(), "max_seconds":longest})
    }

    pub(crate) fn list_temporary_grants(&self) -> Result<serde_json::Value> {
        ensure!(
            self.has_manager() && !self.is_identity_scoped(),
            "IPC_CMD_FORBIDDEN"
        );
        let clients = AllowedClients::load(&self.paths.allowed_clients_path)?;
        let now = Instant::now();
        let groups = Grant::connections(&self.approvals.grants.lock(), now, self);
        let mut rows = Vec::new();
        for group in groups {
            let first = &group[0];
            let Some(client) = clients.find_by_sha384(&parse_sha384_hex(&first.pin)?) else {
                continue;
            };
            if client.role != ClientRole::Act {
                continue;
            }
            let scopes = group.iter().map(|g| {
                let (kind, package, display) = match &g.scope {
                    Scope::App(pkg) => ("app", Some(pkg.as_str()), None),
                    Scope::TemporaryApp(pkg, _) => ("temporary_app", Some(pkg.as_str()), None),
                    Scope::UnidentifiedTap(pkg, id, _) => ("unidentified_tap", Some(pkg.as_str()), Some(id)),
                    Scope::Progress(_) => ("progress", None, None),
                    Scope::Pool => ("pool", None, None),
                };
                serde_json::json!({"viewer": g.session == Session::Viewer, "kind": kind, "package":package,
                    "display_id":display,
                    "actions":if let Scope::TemporaryApp(_, actions)= &g.scope {Some(actions)} else {None},
                    "seconds":g.until.map(|t| (t-now).as_secs().max(1))})
            }).collect::<Vec<_>>();
            rows.push(serde_json::json!({"name":client.label,"sha384":first.pin,
                "handle":Grant::handle(&group),"started_ms":first.created_ms,"grants":scopes}));
        }
        let data = serde_json::json!({"connections":rows});
        ensure!(
            serde_json::to_vec(&data)?.len() < phone_mcp_core::ipc::MAX_FRAME_LEN - 1024,
            "TOO_MANY_GRANTS"
        );
        Ok(data)
    }

    pub(crate) fn end_temporary_grants(&self, pin: &str) -> Result<()> {
        self.end_access(pin, None)
    }

    pub(crate) fn end_temporary_connection(&self, pin: &str, handle: &str) -> Result<()> {
        ensure!(
            handle.len() == 32 && handle.bytes().all(|c| c.is_ascii_hexdigit()),
            "GRANT_CHANGED"
        );
        self.end_access(pin, Some(handle))
    }

    /// End only Act transports with a live temporary grant for this exact leaf.
    /// Pairing, reads, persistent policy and any phone-held display survive.
    fn end_access(&self, pin: &str, handle: Option<&str>) -> Result<()> {
        ensure!(
            self.has_manager() && !self.is_identity_scoped(),
            "IPC_CMD_FORBIDDEN"
        );
        let dir = fs::File::open(&self.paths.pki_dir)?;
        let _lock = crate::authority::PkiLock::acquire(&dir).context("PKI_BUSY")?;
        let clients = AllowedClients::load(&self.paths.allowed_clients_path)?;
        let client = clients
            .find_by_sha384(&parse_sha384_hex(pin)?)
            .context("AGENT_INACTIVE")?;
        ensure!(
            client.role == ClientRole::Act
                && client.sha384 == pin
                && client
                    .policy
                    .approval
                    .managed(self.has_manager())
                    .uses_phone(),
            "APPROVAL_MISMATCH"
        );
        // Serialize with action commits and new grant publication. A stale
        // single-connection request can never fall back to ending all access.
        let _turn = self.policy.write();
        let mut live = self.approvals.grants.lock();
        let now = Instant::now();
        let mut found = false;
        for group in Grant::connections(&live, now, self) {
            let grant = &group[0];
            if grant.pin == pin && handle.is_none_or(|requested| Grant::handle(&group) == requested)
            {
                grant.reason.lock().get_or_insert(Lifetime::EndedByOwner);
                grant.stop.cancel();
                found = true;
            }
        }
        live.retain(|weak| weak.upgrade().is_some_and(|g| g.live(now, self)));
        ensure!(handle.is_none() || found, "GRANT_CHANGED");
        Ok(())
    }

    /// A route can see only whether its own agent is awaiting the owner.
    pub(crate) fn approval_pending(&self) -> bool {
        let Some(scope) = self.identity_scope.as_deref() else {
            return false;
        };
        let now = Instant::now();
        self.approvals
            .pending
            .lock()
            .values()
            .any(|p| p.client.scope() == scope && p.expires > now && !p.response.is_closed())
    }

    pub(crate) fn approval_list(&self) -> Vec<serde_json::Value> {
        self.snapshot(&self.approvals.pending.lock())
    }

    pub(super) fn withdraw_display_approvals(&self, id: u32) {
        self.approvals
            .pending
            .lock()
            .retain(|_, p| p.operation.display() != Some(id));
    }

    fn snapshot(&self, queue: &BTreeMap<String, Pending>) -> Vec<serde_json::Value> {
        let now = Instant::now();
        queue
            .iter()
            .filter(|(_, p)| p.expires > now && !p.response.is_closed())
            .map(|(request, p)| {
                let mut item = serde_json::json!({
                    "request":request, "name":p.client.label, "sha384":p.client.sha384,
                    "seconds":p.expires.saturating_duration_since(now).as_secs()+1,
                    "operation":p.operation, "allow_once":p.operation.allow_once(),
                });
                if p.operation.is_session() {
                    item["duration_options"] = serde_json::json!(GRANT_CHOICES);
                }
                if let Some(tap) = &p.tap {
                    item["tap_review"] = tap.details(&p.client, &p.operation);
                }
                item
            })
            .chain(self.assistance_cards())
            .collect()
    }

    #[cfg(test)]
    async fn resolve_approval(&self, answer: Decision) -> Result<()> {
        self.resolve_approval_checked(answer, async || false).await
    }

    pub(crate) async fn resolve_approval_checked(
        &self,
        answer: Decision,
        locked: impl AsyncFn() -> bool,
    ) -> Result<()> {
        ensure!(
            self.has_manager() && !self.is_identity_scoped(),
            "IPC_CMD_FORBIDDEN"
        );
        let dir = fs::File::open(&self.paths.pki_dir)?;
        // Only retry acquisition. Never consume or resend a decision twice.
        // Probe after each delay without holding either lock over an await.
        for delay in [0, 10, 25, 60, 120] {
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
                ensure!(!locked().await, "PHONE_LOCKED");
            }
            let checked_frame = self.recheck_preview(&answer).await?;
            if checked_frame.is_some() {
                ensure!(!locked().await, "PHONE_LOCKED");
            }
            match crate::authority::PkiLock::acquire(&dir) {
                Ok(_lock) => {
                    return self
                        .approvals
                        .resolve_locked(&self.paths, answer, checked_frame);
                }
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        anyhow::bail!("PKI_BUSY")
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn set_pairing_pending(&self, pending: bool) {
        if self.has_manager()
            && self
                .approvals
                .pairing_pending
                .swap(pending, Ordering::AcqRel)
                != pending
        {
            self.approvals_changed();
            self.wake_approval_ui();
        }
    }

    pub(crate) fn approvals_changed(&self) {
        // Serialize snapshots with queue mutations, including the initial
        // empty snapshot on reconnect. Only the signed Manager sees them.
        let queue = self.approvals.pending.lock();
        if let Some(tx) = self.bridge_push_tx.read().as_ref() {
            let _ = tx.send(IpcMessage::ApprovalChanged {
                operations: self.snapshot(&queue),
                pairing_pending: self.approvals.pairing_pending.load(Ordering::Acquire),
            });
        }
    }

    pub(super) fn wake_approval_ui(&self) {
        // Manager may be frozen even when its IPC connection is open.
        // The intent carries no data or decision capability.
        if self.config.bridge_package != "io.local.phonebridge"
            || !std::path::Path::new("/system/bin/am").is_file()
        {
            return;
        }
        if !self.has_manager() {
            return;
        }
        if self.mode == RuntimeMode::Shell {
            // Shell cannot send the private root broadcast. The verified
            // provider can wake the app, but cannot accept a decision.
            tokio::spawn(async {
                let _ = tokio::time::timeout(
                    Duration::from_secs(4),
                    crate::bridge_ipc::shell_manager_call("prism_wake")
                        .stdout(std::process::Stdio::null())
                        .status(),
                )
                .await;
            });
            return;
        }
        tokio::spawn(async {
            let _ = tokio::time::timeout(
                Duration::from_secs(8),
                tokio::process::Command::new("/system/bin/am")
                    .args([
                        "broadcast",
                        "--user",
                        "0",
                        "--include-stopped-packages",
                        "-a",
                        "io.local.phonebridge.REVIEW_PENDING",
                        "-n",
                        "io.local.phonebridge/.ApprovalReceiver",
                    ])
                    .kill_on_drop(true)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status(),
            )
            .await;
        });
    }

    async fn ask_owner(
        &self,
        client: &Arc<AllowedClientEntry>,
        connection: &ConnectionPermit,
        policy: &CancellationToken,
        operation: Operation,
    ) -> Result<Verdict> {
        ensure!(
            self.has_manager()
                && Some(client.scope()) == self.identity_scope.as_deref()
                && client
                    .policy
                    .approval
                    .managed(self.has_manager())
                    .uses_phone(),
            "PHONE_APPROVAL_UNAVAILABLE"
        );
        current(&self.paths, client)?;
        let request = hex_encode(random_bytes::<32>()?.as_ref());
        let expires = Instant::now() + DECISION_TIMEOUT;
        let (response, result) = oneshot::channel();
        // The router has already matched the tool against the registered tools.
        // Do not serialize Operation here: it may contain private UI details.
        let track_display = matches!(operation, Operation::UnidentifiedTapSession { .. });
        let mut display_change = None;
        let action = match &operation {
            Operation::AppAccess { .. } => Action::Session {
                tool: "request_app_access".into(),
            },
            Operation::UnidentifiedTapSession { changed, .. } => {
                display_change = Some(changed.clone());
                Action::Session {
                    tool: "unidentified_tap".into(),
                }
            }
            Operation::Session { tool, .. } => Action::Session { tool: tool.clone() },
            Operation::Viewer { .. } => Action::Viewer,
            Operation::Once { tool, viewer, .. } => Action::Once {
                tool: tool.clone(),
                viewer: *viewer,
            },
            Operation::Tap { .. } => Action::Tap,
            Operation::DoubleTap { .. } => Action::DoubleTap,
            Operation::Swipe { .. } => Action::Swipe,
            Operation::Input { .. } => Action::Input,
        };
        if let Some(tap) = &connection.tap {
            display_change = Some(tap.subscribe(self)?);
        }
        {
            let mut queue = self.approvals.pending.lock();
            if let Some(id) = operation.display() {
                ensure!(!self.help_in_progress(id), "OWNER_ASSISTANCE");
            }
            ensure!(
                queue.len() < 16 && !queue.values().any(|p| p.client.sha384 == client.sha384),
                "PHONE_APPROVAL_PENDING: check Prism Manager"
            );
            if matches!(operation, Operation::AppAccess { .. }) {
                let now = Instant::now();
                let mut last = self.approvals.app_requests.lock();
                last.retain(|_, then| now.duration_since(*then) < Duration::from_secs(30));
                ensure!(
                    !last.contains_key(client.scope()) && last.len() < 128,
                    "APP_REQUEST_RATE_LIMITED"
                );
                last.insert(client.scope().to_owned(), now);
            }
            queue.insert(
                request.clone(),
                Pending {
                    client: client.clone(),
                    operation,
                    tap: connection.tap.clone(),
                    temporary_apps: self.temporary_apps.clone(),
                    previewed: None,
                    expires,
                    response,
                },
            );
        }
        let mut waiting = Waiting {
            state: self,
            request,
            client,
            action: Some(action),
            outcome: Outcome::Cancelled,
            source: None,
            marker: None,
            duration: None,
        };
        self.approvals_changed();
        self.wake_approval_ui();
        let reply = tokio::select! {
            biased;
            _ = display_invalidated(&mut display_change) => anyhow::bail!("DISPLAY_CHANGED"),
            reply = tokio::time::timeout_at(expires, result) => reply,
        };
        if reply.is_err() || Instant::now() >= expires {
            waiting.outcome = Outcome::TimedOut;
            anyhow::bail!(
                "PHONE_APPROVAL_TIMEOUT: open Prism Manager > Remote > Identities > Requests before trying again"
            );
        }
        let (verdict, source) = reply?.context("PHONE_APPROVAL_CANCELLED")?;
        waiting.source = source;
        if matches!(verdict, Verdict::Denied) {
            waiting.outcome = Outcome::Denied;
            anyhow::bail!("PHONE_APPROVAL_DECLINED: do not retry without owner permission");
        }
        current(&self.paths, client)?;
        waiting.outcome = Outcome::Allowed;
        if let Verdict::Session {
            duration, until, ..
        } = verdict
        {
            waiting.duration = Some(duration);
            let marker = Arc::new(());
            waiting.marker = Some(marker.clone());
            // Queue the row before dispatching the end event, including
            // simultaneous disconnection and approval.
            drop(waiting);
            connection.track_lifetime(
                self,
                marker,
                until,
                policy.clone(),
                if track_display { display_change } else { None },
            );
        }
        Ok(verdict)
    }
}

// Keep the same subscription across the owner's decision and the grant's
// lifetime. A change in between is observed even before the task is polled.
async fn display_invalidated(rx: &mut Option<tokio::sync::watch::Receiver<()>>) {
    if let Some(rx) = rx {
        let _ = rx.changed().await;
    } else {
        std::future::pending::<()>().await;
    }
}

impl ConnectionPermit {
    pub(crate) fn policy_changed(&self) {
        self.reason.lock().get_or_insert(Lifetime::PolicyChanged);
    }

    fn track_lifetime(
        &self,
        state: &DaemonState,
        marker: Arc<()>,
        until: Option<Instant>,
        policy: CancellationToken,
        mut display_change: Option<tokio::sync::watch::Receiver<()>>,
    ) {
        let store = state.store.clone();
        let reason = self.reason.clone();
        let stop = self.stop.clone();
        tokio::spawn(async move {
            let expiry = async {
                match until {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            };
            let ended = tokio::select! {
                biased;
                _ = expiry => Lifetime::Expired,
                _ = policy.cancelled() => Lifetime::PolicyChanged,
                _ = stop.cancelled() => reason.lock().unwrap_or(Lifetime::Disconnected),
                _ = display_invalidated(&mut display_change) => Lifetime::DisplayChanged,
            };
            store.finish_approval(marker, ended);
        });
    }

    /// Called after check() on the live Act transport. Never wait behind a
    /// prompt, renew a deadline, or report another session's grant.
    pub(crate) fn mcp_grant_status(&self, state: &DaemonState, session: &[u8]) -> Option<String> {
        if session.is_empty() || self.approval(state) != AgentApproval::Phone {
            return None;
        }
        let slot = self.mcp_grant.try_lock().ok()?;
        let now = Instant::now();
        let target = Session::Mcp(sha384(session));
        let Some(grant) = slot
            .iter()
            .filter(|g| g.session == target && g.live(now, state))
            .max_by_key(|g| (g.until.is_none(), g.until))
        else {
            return Some("inactive".into());
        };
        Some(match grant.until {
            None => "until-disconnect".into(),
            Some(t) => (t - now).as_secs().max(1).to_string(),
        })
    }

    // new() allocates one client Arc per TLS connection. All HTTP/2 streams
    // on it clone that Arc, while another connection with the same pin cannot.
    pub(crate) fn waiting_for_owner(&self, state: &DaemonState) -> bool {
        let Some(client) = self.client.as_ref() else {
            return false;
        };
        let now = Instant::now();
        !self.stop.is_cancelled()
            && state.identity_scope.as_deref() == Some(client.scope())
            && state.approvals.pending.lock().values().any(|p| {
                Arc::ptr_eq(client, &p.client) && p.expires > now && !p.response.is_closed()
            })
    }

    pub(super) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mcp_grant, &other.mcp_grant)
    }
    pub fn new(stop: CancellationToken, client: Option<AllowedClientEntry>) -> Self {
        Self {
            stop,
            client: client.map(Arc::new),
            usage: Default::default(),
            reason: Default::default(),
            mcp_grant: Default::default(),
            viewer_grant: Default::default(),
            tap: None,
        }
    }

    // Shared by all HTTP/2 streams. A renewal occupies a fresh connection
    // exclusively so no other stream can survive replacement of its pin.
    pub fn admit_request(&self, renewal: bool) -> bool {
        use ConnectionUse::*;
        let mut usage = self.usage.lock();
        *usage = match (*usage, renewal) {
            (Fresh, true) => AuthenticatingRenewal,
            (Fresh | Ordinary, false) => Ordinary,
            _ => return false,
        };
        true
    }

    pub fn begin_renewal(&self) -> Result<()> {
        let mut usage = self.usage.lock();
        ensure!(
            *usage == ConnectionUse::AuthenticatingRenewal,
            "not a renewal connection"
        );
        *usage = ConnectionUse::Renewing;
        Ok(())
    }

    pub fn can_finish_renewal(&self, current: &AllowedClients) -> bool {
        let Some(old) = self.client.as_deref() else {
            return false;
        };
        *self.usage.lock() == ConnectionUse::Renewing
            && old.policy.auto_renew
            && old.is_current()
            && current.clients.iter().any(|new| {
                new.role == ClientRole::Act
                    && new.enrollment_id.as_deref() == Some(old.scope())
                    && new.label == old.label
                    && new.sha384 != old.sha384
                    && new.is_current()
                    && new.policy == old.policy
            })
    }

    pub(crate) fn subscription_transport(&self) -> Option<std::sync::Weak<AllowedClientEntry>> {
        self.client.as_ref().map(Arc::downgrade)
    }

    pub(crate) fn subscription_client(&self) -> Option<&AllowedClientEntry> {
        self.client.as_deref()
    }

    pub fn approval(&self, state: &DaemonState) -> AgentApproval {
        self.client
            .as_ref()
            .map(|c| c.policy.approval.managed(state.has_manager()))
            .unwrap_or_default()
    }

    pub fn check(&self, state: &DaemonState) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "CLIENT_DISCONNECTED");
        if let Some(client) = &self.client {
            ensure!(
                state.identity_scope.as_deref() == Some(client.scope()),
                "AGENT_AUTHORIZATION_CHANGED"
            );
            current(&state.paths, client)?;
            ensure!(
                client.policy.can_control()
                    || state.has_manager() && client.policy.can_ack()
                    || client.policy.can_request_app(state.has_manager()),
                "AGENT_READ_ONLY"
            );
            ensure!(
                !self.approval(state).uses_phone() || state.has_manager(),
                "PHONE_APPROVAL_UNAVAILABLE"
            );
        } else {
            anyhow::bail!("AGENT_AUTHORIZATION_CHANGED");
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn authorize_tool(
        &self,
        state: &DaemonState,
        session: Option<&[u8]>,
        tool: &str,
    ) -> Result<()> {
        let target = if tool == "ack_shared_messages" {
            Target::Progress("test")
        } else {
            Target::Pool
        };
        self.authorize(
            state,
            session,
            &state.act_commit(self.stop.clone())?,
            tool,
            target,
        )
        .await
        .map(|_| ())
    }

    pub fn commit(&self, state: &DaemonState) -> Result<ActCommit> {
        let mut commit = state.act_commit(self.stop.clone())?;
        commit.leaf = Some(self.client.clone().context("AGENT_REQUIRED")?);
        Ok(commit)
    }

    pub fn rule(&self, state: &DaemonState, target: Target<'_>) -> Result<Rule> {
        let client = self.client.as_ref().context("AGENT_REQUIRED")?;
        let effective;
        let p = if let Some(apps) = &state.temporary_apps {
            ensure!(apps.matches(self), "AGENT_AUTHORIZATION_CHANGED");
            match target {
                Target::App(pkg, ..) | Target::Drag(pkg) | Target::UnidentifiedTap(pkg, ..) => {
                    apps.bind(pkg)
                }
                _ => (),
            }
            effective = apps.policy(state, client)?;
            &effective
        } else {
            &client.policy
        };
        let rule = match target {
            Target::UnidentifiedTap(pkg, ..) => {
                ensure!(p.can_control(), "DISPLAY_CONTROL_DISABLED");
                ensure!(p.allows(pkg), "APP_NOT_ALLOWED");
                let rules = p.rules(state.has_manager(), pkg);
                if state.has_manager() && self.approval(state).uses_phone() {
                    rules.unidentified_tap_rule()
                } else {
                    rules.tap.intersect(Rule::Once)
                }
            }
            Target::Progress(id) => {
                ensure!(state.has_manager() && p.can_ack(), "ACK_NOT_ALLOWED");
                p.progress_rule(id)
            }
            Target::App(pkg, action, submit) => {
                ensure!(p.can_control(), "DISPLAY_CONTROL_DISABLED");
                ensure!(p.allows(pkg), "APP_NOT_ALLOWED");
                let rules = p.rules(state.has_manager(), pkg);
                let rule = rules.rule(action);
                if submit {
                    rule.intersect(rules.submit)
                } else {
                    rule
                }
            }
            Target::Drag(pkg) => {
                let rules = p.rules(state.has_manager(), pkg);
                // A short drag can activate the control on UP. It still
                // requires one-off review in protected apps, even on Auto.
                let tap = if state.has_manager()
                    && crate::actuation::SENSITIVE_RAW_TAP_PACKAGES.contains(&pkg)
                {
                    rules.unidentified_tap_rule()
                } else {
                    rules.tap
                };
                rules.swipe.intersect(tap)
            }
            Target::Help(pkg) => {
                ensure!(
                    client.policy.can_control() && client.policy.allows(pkg),
                    "APP_NOT_ALLOWED"
                );
                ensure!(
                    p.rules(state.has_manager(), pkg).allows_help(),
                    "ACTION_NOT_ALLOWED"
                );
                // The takeover card is itself the decision. It must not
                // create a temporary grant for unrelated app input.
                Rule::Auto
            }
            Target::Pool => {
                ensure!(p.can_control(), "DISPLAY_CONTROL_DISABLED");
                if p.permissions.is_none() && self.approval(state) == AgentApproval::Phone {
                    Rule::Session
                } else {
                    Rule::Auto
                }
            }
        };
        ensure!(rule != Rule::Deny, "ACTION_NOT_ALLOWED");
        Ok(rule)
    }

    pub async fn authorize(
        &self,
        state: &DaemonState,
        session: Option<&[u8]>,
        commit: &ActCommit,
        tool: &str,
        target: Target<'_>,
    ) -> Result<bool> {
        self.check(state)?;
        let rule = self.rule(state, target)?;
        let (scope, package) = match target {
            Target::UnidentifiedTap(pkg, id, before) => (
                Scope::UnidentifiedTap(pkg.into(), id, before.clone()),
                Some(pkg.to_owned()),
            ),
            Target::Pool => (Scope::Pool, None),
            Target::App(pkg, ..) | Target::Help(pkg) | Target::Drag(pkg) => {
                (Scope::App(pkg.to_owned()), Some(pkg.to_owned()))
            }
            Target::Progress(id) => (Scope::Progress(id.to_owned()), None),
        };
        let waited = match rule {
            Rule::Auto => false,
            Rule::Deny => anyhow::bail!("ACTION_NOT_ALLOWED"),
            Rule::Once => {
                self.single(
                    state,
                    Operation::Once {
                        tool: tool.to_owned(),
                        package,
                        viewer: false,
                    },
                )
                .await?;
                true
            }
            Rule::Session => {
                let id = session
                    .filter(|s| !s.is_empty())
                    .context("MISSING_MCP_SESSION")?;
                let operation = match target {
                    Target::UnidentifiedTap(pkg, display_id, expected) => {
                        let changed = state
                            .input_view(display_id, |vd| {
                                (VdTarget::from(vd) == *expected)
                                    .then(|| vd.input.tap_scope.subscribe())
                            })?
                            .flatten()
                            .context("DISPLAY_CHANGED")?;
                        Operation::UnidentifiedTapSession {
                            package: pkg.into(),
                            display_id,
                            changed,
                        }
                    }
                    _ => Operation::Session {
                        tool: tool.to_owned(),
                        package,
                    },
                };
                self.session(
                    state,
                    Session::Mcp(sha384(id)),
                    scope,
                    operation,
                    commit,
                    true,
                )
                .await?
            }
        };
        commit.run(|| self.check(state))?;
        Ok(waited)
    }

    #[cfg(test)]
    pub fn controls_display(&self) -> bool {
        self.client.as_ref().is_some_and(|c| c.policy.can_control())
    }

    pub fn can_watch(&self, state: &DaemonState) -> bool {
        self.client.as_ref().is_some_and(|c| {
            c.policy.viewer_access() != DisplayAccess::Off
                && c.role == ClientRole::Act
                && state.identity_scope.as_deref() == Some(c.scope())
                && !self.stop.is_cancelled()
                && current(&state.paths, c).is_ok()
        })
    }

    #[cfg(test)]
    pub async fn authorize_viewer(&self, state: &DaemonState) -> Result<()> {
        self.viewer(
            state,
            None,
            &[],
            false,
            &state.act_commit(self.stop.clone())?,
        )
        .await
    }

    pub async fn viewer(
        &self,
        state: &DaemonState,
        pkg: Option<&str>,
        actions: &[Capability],
        continuation: bool,
        commit: &ActCommit,
    ) -> Result<()> {
        self.check(state)?;
        let policy = &self.client.as_ref().context("AGENT_REQUIRED")?.policy;
        ensure!(
            policy.can_control() && policy.viewer_access() == DisplayAccess::Control,
            "VIEWER_CONTROL_DISABLED"
        );
        if let Some(pkg) = pkg {
            ensure!(policy.allows(pkg), "APP_NOT_ALLOWED");
        }
        if actions == [Capability::Destroy] && state.has_manager() {
            ensure!(
                policy.permissions.as_ref().is_none_or(|p| p.viewer_destroy),
                "VIEWER_DESTROY_DISABLED"
            );
            self.single(
                state,
                Operation::Once {
                    tool: "destroy".into(),
                    package: pkg.map(str::to_owned),
                    viewer: true,
                },
            )
            .await?;
            return commit.run(|| self.check(state));
        }
        if policy.permissions.is_some() {
            let pkg = pkg.context("DISPLAY_CHANGED")?;
            // A desktop pointer can either tap or drag. Never let raw input
            // bypass a blocked or per-operation-only capability.
            let rules = policy.rules(state.has_manager(), pkg);
            ensure!(
                !actions.is_empty()
                    && actions
                        .iter()
                        .all(|a| matches!(rules.rule(*a), Rule::Session | Rule::Auto)),
                "VIEWER_ACTION_DISABLED"
            );
        }
        if self.approval(state).uses_phone() {
            self.session(
                state,
                Session::Viewer,
                pkg.map_or(Scope::Pool, |p| Scope::App(p.into())),
                Operation::Viewer {
                    package: pkg.map(str::to_owned),
                },
                commit,
                !continuation,
            )
            .await?;
        }
        commit.run(|| self.check(state))
    }

    async fn session(
        &self,
        state: &DaemonState,
        session: Session,
        scope: Scope,
        operation: Operation,
        commit: &ActCommit,
        allow_prompt: bool,
    ) -> Result<bool> {
        let policy = state.act_permit()?;
        // Even on one multiplexed transport, a viewer prompt must neither
        // consume nor suspend an existing grant for an MCP session.
        let slot = match session {
            Session::Mcp(_) => &self.mcp_grant,
            Session::Viewer => &self.viewer_grant,
        };
        let mut grant = slot.try_lock().context("PHONE_APPROVAL_PENDING")?;
        let now = Instant::now();
        grant.retain(|g| g.live(now, state));
        if let Scope::TemporaryApp(pkg, _) = &scope {
            ensure!(
                !grant.iter().any(|g| g.session == session
                    && matches!(&g.scope, Scope::TemporaryApp(name, _) if name == pkg)),
                "APP_ACCESS_ALREADY_GRANTED"
            );
        }
        if let Some(g) = grant
            .iter()
            .find(|g| g.session == session && g.scope == scope)
        {
            commit.limit(g.until);
            return Ok(false);
        }
        // A failed or expired DOWN must not trigger new prompts on MOVE/UP.
        ensure!(allow_prompt, "APPROVAL_EXPIRED");
        ensure!(grant.len() < 96, "GRANT_LIMIT");
        let ticket = random_bytes::<16>()?;
        let Verdict::Session { until, actions, .. } =
            self.wait_for_owner(state, operation, &policy).await?
        else {
            anyhow::bail!("APPROVAL_MISMATCH");
        };
        let scope = match (scope, actions) {
            (Scope::TemporaryApp(pkg, _), Some(actions)) => Scope::TemporaryApp(pkg, actions),
            (Scope::TemporaryApp(..), _) | (_, Some(_)) => anyhow::bail!("APPROVAL_MISMATCH"),
            (scope, None) => scope,
        };
        commit.limit(until);
        let granted = Arc::new(Grant {
            ticket: *ticket,
            created_ms: now_epoch_ms(),
            reason: self.reason.clone(),
            scope,
            transport: Arc::downgrade(&self.usage),
            pin: self
                .client
                .as_ref()
                .context("AGENT_REQUIRED")?
                .sha384
                .clone(),
            stop: self.stop.clone(),
            session,
            until,
            policy,
        });
        let mut live = state.approvals.grants.lock();
        ensure!(granted.live(Instant::now(), state), "APPROVAL_EXPIRED");
        live.retain(|g| g.strong_count() != 0);
        live.push(Arc::downgrade(&granted));
        grant.push(granted);
        Ok(true)
    }

    pub async fn single(&self, state: &DaemonState, operation: Operation) -> Result<()> {
        self.check(state)?;
        ensure!(!operation.is_session(), "APPROVAL_MISMATCH");
        let verdict = self
            .wait_for_owner(state, operation, &state.act_permit()?)
            .await?;
        ensure!(matches!(verdict, Verdict::Once), "APPROVAL_MISMATCH");
        Ok(())
    }

    async fn wait_for_owner(
        &self,
        state: &DaemonState,
        operation: Operation,
        policy: &CancellationToken,
    ) -> Result<Verdict> {
        let verdict = tokio::select! {
            biased;
            _ = self.stop.cancelled() => anyhow::bail!("CLIENT_DISCONNECTED"),
            _ = policy.cancelled() => anyhow::bail!("ACT_PAUSED_BY_USER"),
            result = state.ask_owner(self.client.as_ref().context("AGENT_REQUIRED")?,self,policy,operation) => result?,
        };
        ensure!(!policy.is_cancelled(), "ACT_PAUSED_BY_USER");
        self.check(state)?;
        Ok(verdict)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use phone_mcp_core::config::{DaemonConfig, IdentityPolicy};
    use tempfile::TempDir;
    use zeroize::Zeroizing;

    pub(in crate::state) fn setup(
        approval: AgentApproval,
    ) -> (TempDir, DaemonState, DaemonState, ConnectionPermit) {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(tmp.path()));
        paths.ensure_dirs().unwrap();
        let owner = DaemonState::new(
            RuntimeMode::Root,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x44; 32]),
            vec![],
        )
        .unwrap();
        let pin = "23".repeat(48);
        let client = AllowedClientEntry {
            label: "test-agent".into(),
            role: ClientRole::Act,
            sha384: pin.clone(),
            act_pin: pin.clone(),
            enrollment_id: None,
            expires_at: None,
            policy: IdentityPolicy {
                approval,
                packages: Some(vec!["org.example.calculator".into()]),
                auto_renew: false,
                shared_threads: vec![],
                ..Default::default()
            },
        };
        let mut reader = client.clone();
        reader.sha384 = "45".repeat(48);
        reader.role = ClientRole::Readonly;
        fs::write(owner.paths.pki_dir.join("authority.json"), b"{}").unwrap();
        AllowedClients {
            clients: vec![client.clone(), reader],
            ..Default::default()
        }
        .save(&owner.paths.allowed_clients_path)
        .unwrap();
        let scoped = owner.for_identity(Some(pin));
        (
            tmp,
            owner,
            scoped,
            ConnectionPermit::new(CancellationToken::new(), Some(client)),
        )
    }

    fn scoped(viewer_destroy: bool) -> (TempDir, DaemonState, DaemonState, ConnectionPermit) {
        use phone_mcp_core::permissions::{AppRules, Permissions};
        let (dir, owner, state, _) = setup(AgentApproval::Phone);
        let mut clients = AllowedClients::load(&state.paths.allowed_clients_path).unwrap();
        let mut perms = Permissions::closed();
        perms.progress = Rule::Session;
        perms.viewer = DisplayAccess::Control;
        perms.viewer_destroy = viewer_destroy;
        perms.apps.insert(
            "org.example.calculator".into(),
            AppRules {
                swipe: Rule::Auto,
                submit: Rule::Deny,
                destroy: Rule::Once,
                ..AppRules::uniform(Rule::Session)
            },
        );
        perms
            .apps
            .insert("org.example.clock".into(), AppRules::uniform(Rule::Session));
        for leaf in &mut clients.clients {
            let p = &mut leaf.policy;
            p.display_access = Some(DisplayAccess::Control);
            p.shared_threads = vec![format!("r_{}", "a".repeat(32))];
            p.acknowledge = Some(true);
            p.packages = Some(perms.apps.keys().cloned().collect());
            p.permissions = Some(perms.clone());
            p.validate().unwrap();
        }
        clients.save(&state.paths.allowed_clients_path).unwrap();
        let permit =
            ConnectionPermit::new(CancellationToken::new(), Some(clients.clients[0].clone()));
        (dir, owner, state, permit)
    }

    fn set_requests(state: &DaemonState, enabled: bool, paused: bool) -> ConnectionPermit {
        use crate::app_policies::manage;
        use serde_json::json;
        let paths = &state.paths;
        let list = manage(paths, json!({"op":"list"})).unwrap();
        let row = &list["identities"][0];
        let change = json!({"op":"assign","sha384":row["sha384"],"policies":row["policies"],
            "paused":paused,"ask_unlisted":enabled});
        let revision = &list["revision"];
        let review = manage(
            paths,
            json!({"op":"preview","change":change,"revision":revision}),
        )
        .unwrap();
        manage(
            paths,
            json!({"op":"commit","change":change,"revision":revision,"review":review["review"]}),
        )
        .unwrap();
        ConnectionPermit::new(
            CancellationToken::new(),
            Some(state.identity_entry().unwrap()),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn unlisted_access_is_narrowed_by_owner_and_expires_at_dispatch() {
        use Capability::*;
        let (_dir, owner, state, off) = scoped(false);
        let pkg = "org.example.temporary";
        let id = Some(b"only-this-session".as_slice());
        assert!(
            off.request_app(
                &state,
                id,
                &off.commit(&state).unwrap(),
                pkg.into(),
                vec![Launch],
                "test".into()
            )
            .await
            .is_err()
        );
        crate::app_policies::initialize(&state.paths).unwrap();
        let first = set_requests(&state, true, false);
        let other = ConnectionPermit::new(
            CancellationToken::new(),
            Some(state.identity_entry().unwrap()),
        );
        let commit = first.commit(&state).unwrap();
        let ask = |pkg: &str, actions| {
            first.request_app(&state, id, &commit, pkg.into(), actions, "test".into())
        };
        for pkg in [
            "org.example.calculator",
            "io.local.vdhost",
            "com.ccb.example",
            "invalid",
            "x.y/z",
        ] {
            assert!(ask(pkg, vec![Launch]).await.is_err());
        }
        for actions in [
            vec![],
            vec![Tap],
            vec![Launch, Launch],
            vec![Launch, Submit],
        ] {
            assert!(ask(pkg, actions).await.is_err());
        }
        assert!(owner.approval_list().is_empty());
        let approve = async {
            let mut invalid = pending(&owner, true).await;
            assert_eq!(owner.approval_list()[0]["operation"]["kind"], "app_access");
            invalid.actions = Some(vec![Launch, Key]);
            assert!(owner.resolve_approval(invalid).await.is_err());
            let mut quick = pending(&owner, true).await;
            quick.source = Some(Source::Notification);
            assert!(owner.resolve_approval(quick).await.is_err());
            let mut selected = pending(&owner, true).await;
            selected.actions = Some(vec![Launch, Tap]);
            owner.resolve_approval(selected).await.unwrap();
        };
        let result = tokio::join!(ask(pkg, vec![Launch, Tap, Text, Destroy]), approve)
            .0
            .unwrap();
        assert_eq!(result["actions"], serde_json::json!(["launch", "tap"]));
        assert_eq!(result["launched"], false);
        assert!(state.check_app(pkg).is_err());
        assert!(ask(pkg, vec![Launch, Destroy]).await.is_err());
        assert!(
            other
                .request_app(
                    &state,
                    id,
                    &other.commit(&state).unwrap(),
                    "other.app".into(),
                    vec![Launch],
                    "test".into()
                )
                .await
                .unwrap_err()
                .to_string()
                .contains("RATE_LIMITED")
        );
        let mut call = state.clone();
        let dispatch = first.commit(&state).unwrap();
        let separate = first.commit(&state).unwrap();
        let mut permanent = state.clone();
        first.scope_apps(&mut permanent, id, &separate);
        permanent.check_app("org.example.calculator").unwrap();
        first.scope_apps(&mut call, id, &dispatch);
        call.check_app(pkg).unwrap();
        assert!(
            call.for_identity(state.identity_scope.clone())
                .check_app(pkg)
                .is_err()
        );
        assert!(other.rule(&call, Target::App(pkg, Tap, false)).is_err());
        assert_eq!(
            first.rule(&call, Target::App(pkg, Tap, false)).unwrap(),
            Rule::Auto
        );
        assert_eq!(
            call.identity_policy()
                .unwrap()
                .rules(true, pkg)
                .unidentified_tap_rule(),
            Rule::Once
        );
        assert!(first.rule(&call, Target::App(pkg, Tap, true)).is_err());
        assert!(first.rule(&call, Target::Help(pkg)).is_err());
        for cap in [Destroy, Text, Key, Swipe, Submit] {
            assert!(first.rule(&call, Target::App(pkg, cap, false)).is_err());
        }
        let mut wrong = state.clone();
        first.scope_apps(
            &mut wrong,
            Some(b"different"),
            &first.commit(&state).unwrap(),
        );
        assert!(wrong.check_app(pkg).is_err());
        other.scope_apps(&mut wrong, id, &other.commit(&state).unwrap());
        assert!(wrong.check_app(pkg).is_err());
        call.snapshots.insert(crate::screen_tree::make_snapshot(
            "temporary".into(),
            1,
            12,
            pkg.into(),
            720,
            1280,
            vec![],
        ));
        assert!(call.snapshots.get("temporary").is_some());
        assert!(state.snapshots.latest_for_display(12).is_none());
        assert!(wrong.snapshots.get("temporary").is_none());
        assert!(
            call.for_identity(state.identity_scope.clone())
                .snapshots
                .latest()
                .is_none()
        );
        state.snapshots.clear_display(12);
        assert!(call.snapshots.get("temporary").is_none());
        let live = owner.list_temporary_grants().unwrap();
        assert_eq!(live["connections"][0]["grants"][0]["kind"], "temporary_app");
        assert_eq!(
            live["connections"][0]["grants"][0]["actions"],
            result["actions"]
        );
        dispatch.run(|| Ok(())).unwrap();
        tokio::time::advance(Duration::from_secs(601)).await;
        assert!(call.check_app(pkg).is_err());
        assert!(dispatch.run(|| Ok(())).is_err());
        separate.run(|| Ok(())).unwrap();
        assert!(
            owner.list_temporary_grants().unwrap()["connections"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn ask_only_can_never_authorize_by_itself_and_pause_revokes_it() {
        use Capability::*;
        let (_dir, owner, state, _) = setup(AgentApproval::ReadOnly);
        let link = set_requests(&state, true, false);
        let pkg = "org.example.clock";
        let id = Some(b"only".as_slice());
        assert!(!link.controls_display() && !state.can_view_displays());
        let commit = link.commit(&state).unwrap();
        assert!(link.rule(&state, Target::Pool).is_err());
        let request = || {
            link.request_app(
                &state,
                id,
                &commit,
                pkg.into(),
                vec![Launch, Destroy],
                "test".into(),
            )
        };
        let deny = async {
            owner
                .resolve_approval(pending(&owner, false).await)
                .await
                .unwrap();
        };
        assert!(
            tokio::join!(request(), deny)
                .0
                .unwrap_err()
                .to_string()
                .contains("DECLINED")
        );
        tokio::time::advance(Duration::from_secs(31)).await;
        let approve = async {
            let mut too_long = pending(&owner, true).await;
            too_long.source = Some(Source::Notification);
            too_long.duration = Some(GrantDuration::Minutes(30));
            assert!(owner.resolve_approval(too_long).await.is_err());
            let mut yes = pending(&owner, true).await;
            yes.source = Some(Source::Notification);
            owner.resolve_approval(yes).await.unwrap();
        };
        assert!(tokio::join!(request(), approve).0.is_ok());
        let mut active = state.clone();
        link.scope_apps(&mut active, id, &commit);
        active.check_app(pkg).unwrap();
        assert!(!link.can_watch(&active));
        assert!(!state.can_view_displays());
        let paused = set_requests(&state, true, true);
        assert!(link.check(&state).is_err());
        assert!(active.check_app(pkg).is_err());
        assert!(paused.check(&state).is_err());
        let resumed = set_requests(&state, true, false);
        assert!(resumed.check(&state).is_ok());
        assert!(state.check_app(pkg).is_err());
        tokio::time::advance(Duration::from_secs(31)).await;
        let locked = async {
            let mut stale = pending(&owner, true).await;
            stale.source = Some(Source::Notification);
            set_requests(&state, false, false);
            assert!(owner.resolve_approval(stale).await.is_err());
            resumed.stop.cancel();
        };
        let commit = resumed.commit(&state).unwrap();
        let late =
            resumed.request_app(&state, id, &commit, pkg.into(), vec![Launch], "test".into());
        assert!(tokio::join!(late, locked).0.is_err());
        assert!(owner.approval_list().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn app_policy_publish_invalidates_live_grant_dispatch_and_pending_approval() {
        use crate::app_policies::{initialize, manage};
        use serde_json::json;
        let (_dir, owner, state, _) = scoped(false);
        let paths = &state.paths;
        initialize(paths).unwrap();
        let clients = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        let leaf = clients
            .clients
            .iter()
            .find(|c| c.role == ClientRole::Act)
            .unwrap();
        let link = ConnectionPermit::new(CancellationToken::new(), Some(leaf.clone()));
        let commit = link.commit(&state).unwrap();
        let ask = |pkg| {
            link.authorize(
                &state,
                Some(b"approved"),
                &commit,
                "tap",
                Target::App(pkg, Capability::Tap, false),
            )
        };
        let allow = async {
            owner
                .resolve_approval(pending(&owner, true).await)
                .await
                .unwrap();
        };
        let calc = "org.example.calculator";
        assert!(tokio::join!(ask(calc), allow).0.unwrap());
        assert!(!ask(calc).await.unwrap());
        let list = manage(paths, json!({"op":"list"})).unwrap();
        let row = &list["identities"][0];
        let change =
            json!({"op":"assign","sha384":row["sha384"],"policies":row["policies"],"paused":true});
        let result = manage(
            paths,
            json!({"op":"preview","change":change,"revision":list["revision"]}),
        )
        .unwrap();
        let update = async {
            let answer = pending(&owner, true).await;
            manage(paths,json!({"op":"commit","change":change,"revision":list["revision"],"review":result["review"]})).unwrap();
            assert!(owner.resolve_approval(answer).await.is_err());
            assert!(link.check(&state).is_err());
            assert!(commit.check_lifecycle(&state).is_err());
            link.stop.cancel();
        };
        assert!(tokio::join!(ask("org.example.clock"), update).0.is_err());
        let fresh = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        let now = fresh
            .clients
            .iter()
            .find(|c| c.role == ClientRole::Act)
            .unwrap();
        assert!(now.policy.can_ack());
        assert!(!now.policy.can_control());
        assert!(now.policy.packages.as_ref().unwrap().is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn same_connection_requires_separate_app_binding_and_viewer_decisions() {
        let (_dir, owner, state, link) = scoped(false);
        let calc = "org.example.calculator";
        let clock = "org.example.clock";
        let first = format!("b:{}", "1".repeat(32));
        let second = format!("b:{}", "2".repeat(32));
        let original = link.commit(&state).unwrap();
        assert_eq!(
            link.rule(&state, Target::Drag(calc)).unwrap(),
            Rule::Session
        );
        original.check_lifecycle(&state).unwrap();
        let decide = async |kind: &str| {
            let answer = pending(&owner, true).await;
            let row = &owner.approval_list()[0];
            assert_eq!(row["operation"]["kind"], kind);
            assert!(!row.to_string().contains(&first));
            owner.resolve_approval(answer).await.unwrap();
        };
        let tap = Target::App(calc, Capability::Tap, false);
        let ask = |target| link.authorize(&state, Some(b"s"), &original, "tap", target);
        assert!(tokio::join!(ask(tap), decide("session")).0.unwrap());
        assert!(!ask(tap).await.unwrap());
        assert!(
            !ask(Target::App(calc, Capability::Swipe, false))
                .await
                .unwrap()
        );
        assert!(
            ask(Target::App(calc, Capability::Text, true))
                .await
                .is_err()
        );
        assert!(
            ask(Target::App("org.example.other", Capability::Tap, false))
                .await
                .is_err()
        );
        assert!(
            tokio::join!(
                ask(Target::App(clock, Capability::Tap, false)),
                decide("session")
            )
            .0
            .unwrap()
        );
        for id in [&first, &second] {
            let target = Target::Progress(id);
            assert!(
                tokio::join!(
                    link.authorize(&state, Some(b"s"), &original, "ack_shared_messages", target),
                    decide("session")
                )
                .0
                .unwrap()
            );
            assert!(!ask(target).await.unwrap());
        }
        assert!(!ask(tap).await.unwrap());
        for _ in 0..2 {
            assert!(
                tokio::join!(
                    ask(Target::App(calc, Capability::Destroy, false)),
                    decide("once")
                )
                .0
                .unwrap()
            );
        }
        assert!(
            link.viewer(
                &state,
                Some(calc),
                &[Capability::Tap, Capability::Swipe],
                true,
                &original
            )
            .await
            .is_err()
        );
        tokio::join!(
            link.viewer(
                &state,
                Some(calc),
                &[Capability::Tap, Capability::Swipe],
                false,
                &original
            ),
            decide("viewer")
        )
        .0
        .unwrap();
        assert!(
            link.viewer(&state, Some(calc), &[Capability::Destroy], false, &original)
                .await
                .is_err()
        );
        assert!(
            link.viewer(
                &state,
                Some(calc),
                &[Capability::Key, Capability::Submit],
                false,
                &original
            )
            .await
            .is_err()
        );
        let counts = owner.temporary_grants(&"23".repeat(48));
        assert_eq!(counts["mcp"], 1);
        assert_eq!(counts["viewer"], 1);
        tokio::time::advance(Duration::from_secs(600)).await;
        assert!(
            original
                .run(|| Ok(()))
                .unwrap_err()
                .to_string()
                .contains("APPROVAL_EXPIRED")
        );
        assert_eq!(owner.temporary_grants(&"23".repeat(48))["mcp"], 0);
        let current = link.commit(&state).unwrap();
        current.check_lifecycle(&state).unwrap();
        let mut clients = AllowedClients::load(&state.paths.allowed_clients_path).unwrap();
        for leaf in &mut clients.clients {
            leaf.policy.revision = Some(10);
        }
        clients.save(&state.paths.allowed_clients_path).unwrap();
        assert!(current.check_lifecycle(&state).is_err());
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn unidentified_taps_require_opt_in_and_cannot_expand_submit_or_drag() {
        use phone_mcp_core::permissions::AppRules;
        let (_dir, owner, state, permit) = scoped(false);
        let pkg = "com.tencent.mobileqq";
        let (_tmp, _display_state, vd) = crate::actuation::tests::test_display();
        let vd = VdTarget::from(&vd);
        let raw = Target::UnidentifiedTap(pkg, 7, &vd);
        let connection = |unidentified_tap| {
            let mut client = permit.client.as_deref().unwrap().clone();
            client.policy.packages = Some(vec![pkg.into()]);
            let apps = &mut client.policy.permissions.as_mut().unwrap().apps;
            apps.clear();
            apps.insert(
                pkg.into(),
                AppRules {
                    submit: Rule::Deny,
                    unidentified_tap,
                    ..AppRules::uniform(Rule::Auto)
                },
            );
            client.policy.validate().unwrap();
            ConnectionPermit::new(CancellationToken::new(), Some(client))
        };
        assert_eq!(connection(None).rule(&state, raw).unwrap(), Rule::Once);
        let auto = connection(Some(Rule::Auto));
        assert_eq!(auto.rule(&state, raw).unwrap(), Rule::Auto);
        assert!(
            auto.rule(&state, Target::App(pkg, Capability::Tap, true))
                .is_err()
        );
        let denied = connection(Some(Rule::Deny));
        assert!(denied.rule(&state, raw).is_err());
        assert!(denied.rule(&state, Target::Drag(pkg)).is_err());
        assert_eq!(
            denied
                .rule(&state, Target::App(pkg, Capability::Tap, false))
                .unwrap(),
            Rule::Auto
        );
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn tap_preview_requires_live_owner_request_and_unchanged_frame() {
        use crate::{actuation::InputIntent, gate::DeviceWindowState};
        use serde_json::json;
        let (_dir, owner, state, connection) = scoped(false);
        let pkg = "org.example.calculator";
        let (_, _, mut vd) = crate::actuation::tests::test_display();
        vd.owner = state.identity_scope.clone();
        vd.foreground_pkg = Some(pkg.into());
        owner.insert_vd_entry(vd).unwrap();
        let mut request = connection.clone();
        let target = Target::App(pkg, Capability::Tap, false);
        let win = DeviceWindowState {
            display_id: 7,
            screen_on: true,
            locked: false,
            ce_unlocked: true,
            foreground_pkg: pkg.into(),
            foreground_activity: "private activity".into(),
            visible_windows: vec![],
            flag_secure: false,
        };
        let intent = InputIntent::observe(&state, 7).unwrap();
        request.describe_tap(&intent, &win, [35, 73], target, false);
        assert!(connection.tap.is_none());
        let commit = request.commit(&state).unwrap();
        let prompt = request.authorize(&state, Some(b"one"), &commit, "tap", target);
        let verify = async {
            let answer = pending(&owner, true).await;
            let row = owner.approval_list().remove(0);
            assert_eq!(
                row["tap_review"],
                json!({"reason":"policy","display_id":7,
                "package":pkg,"x":35,"y":73,"tap":"session"})
            );
            assert!(!row.to_string().contains("private activity"));
            let mut selection = json!({"request":answer.request,"sha384":answer.sha384});
            assert!(state.preview_tap(selection.clone()).await.is_err());
            selection["display_id"] = json!(0);
            assert!(owner.preview_tap(selection).await.is_err());
            let other = json!({"request":answer.request,"sha384":"45".repeat(48)});
            assert_eq!(
                owner.preview_tap(other).await.unwrap_err().to_string(),
                "APPROVAL_MISMATCH"
            );
            // Simulate a preview completing while an approval without a frame
            // was in flight. A second preview cannot replace the baseline.
            {
                let mut queue = owner.approvals.pending.lock();
                let p = queue.get_mut(&answer.request).unwrap();
                assert!(p.matches_preview([1; 48]));
                assert!(p.matches_preview([1; 48]));
                assert!(!p.matches_preview([2; 48]));
            }
            for checked in [None, Some([2; 48])] {
                let allow = pending(&owner, true).await;
                let err = owner
                    .approvals
                    .resolve_locked(&owner.paths, allow, checked)
                    .unwrap_err();
                assert_eq!(err.to_string(), "PREVIEW_CHANGED");
            }
            assert_eq!(row["tap_review"], owner.approval_list()[0]["tap_review"]);
            // Denial never needs a new Android capture.
            owner
                .resolve_approval(pending(&owner, false).await)
                .await
                .unwrap();
            let stale = json!({"request":answer.request,"sha384":answer.sha384});
            assert_eq!(
                owner.preview_tap(stale).await.unwrap_err().to_string(),
                "APPROVAL_EXPIRED"
            );
        };
        let (outcome, ()) = tokio::join!(prompt, verify);
        assert!(outcome.unwrap_err().to_string().contains("DECLINED"));
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn unidentified_taps_need_separate_display_and_session_grants() {
        let (_dir, owner, state, _) = scoped(false);
        let package = "com.tencent.mobileqq";
        let mut clients = AllowedClients::load(&owner.paths.allowed_clients_path).unwrap();
        for c in &mut clients.clients {
            c.policy.packages = Some(vec![package.into()]);
            let apps = &mut c.policy.permissions.as_mut().unwrap().apps;
            apps.clear();
            let mut rules = phone_mcp_core::permissions::AppRules::uniform(Rule::Session);
            rules.unidentified_tap = Some(Rule::Session);
            apps.insert(package.into(), rules);
        }
        clients.save(&owner.paths.allowed_clients_path).unwrap();
        let connection =
            || ConnectionPermit::new(CancellationToken::new(), Some(clients.clients[0].clone()));
        let link = connection();
        let (_, _, mut vd) = crate::actuation::tests::test_display();
        vd.owner = state.identity_scope.clone();
        vd.foreground_pkg = Some(package.into());
        owner.insert_vd_entry(vd.clone()).unwrap();
        vd.display_id = 8;
        vd.name = "other".into();
        vd.created_seq = 2;
        vd.input = Default::default();
        owner.insert_vd_entry(vd).unwrap();
        let commit = link.commit(&state).unwrap();
        let manager = &owner;
        let approve = |kind: &'static str| async move {
            let mut answer = pending(manager, true).await;
            let row = manager.approval_list().remove(0);
            assert_eq!(row["operation"]["kind"], kind);
            if kind == "unidentified_tap_session" {
                assert_eq!(row["allow_once"], false);
                assert!(row["duration_options"].is_array());
                answer.source = Some(Source::Notification);
                assert!(manager.resolve_approval(answer).await.is_err());
                answer = pending(manager, true).await;
            }
            manager.resolve_approval(answer).await.unwrap();
        };
        let ordinary = Target::App(package, Capability::Tap, false);
        assert!(
            tokio::join!(
                link.authorize(&state, Some(b"a"), &commit, "tap", ordinary),
                approve("session")
            )
            .0
            .unwrap()
        );
        let first = crate::actuation::vd_target(&state, 7).unwrap();
        let second = crate::actuation::vd_target(&state, 8).unwrap();
        let raw = Target::UnidentifiedTap(package, 7, &first);
        let other = Target::UnidentifiedTap(package, 8, &second);
        let ask = |session, target| link.authorize(&state, Some(session), &commit, "tap", target);
        let confirm = || approve("unidentified_tap_session");
        assert!(tokio::join!(ask(b"a", raw), confirm()).0.unwrap());
        assert!(!ask(b"a", raw).await.unwrap());
        assert!(tokio::join!(ask(b"b", raw), confirm()).0.unwrap());
        assert!(tokio::join!(ask(b"a", other), confirm()).0.unwrap());
        let separate = connection();
        let permit = separate.commit(&state).unwrap();
        assert!(
            tokio::join!(
                separate.authorize(&state, Some(b"a"), &permit, "tap", raw),
                confirm()
            )
            .0
            .unwrap()
        );
        owner.set_vd_human_lock(7, true).unwrap();
        owner.set_vd_human_lock(7, false).unwrap();
        assert_eq!(
            owner.list_temporary_grants().unwrap()["connections"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        let fresh = crate::actuation::vd_target(&state, 7).unwrap();
        assert!(
            tokio::join!(
                ask(b"a", Target::UnidentifiedTap(package, 7, &fresh)),
                confirm()
            )
            .0
            .unwrap()
        );
        assert!(!ask(b"a", other).await.unwrap());
        assert!(!ask(b"a", ordinary).await.unwrap());
        // Changing control while a new approval is on screen retires it,
        // including a rapid lock-unlock before the waiter is scheduled.
        let interrupt = async {
            let stale = pending(&owner, true).await;
            owner.set_vd_human_lock(8, true).unwrap();
            owner.set_vd_human_lock(8, false).unwrap();
            stale
        };
        let (attempt, stale) = tokio::join!(ask(b"c", other), interrupt);
        assert_eq!(attempt.unwrap_err().to_string(), "DISPLAY_CHANGED");
        assert!(owner.resolve_approval(stale).await.is_err());
        assert!(owner.approval_list().is_empty());
        tokio::task::yield_now().await;
        let history = owner.store.approval_history(false).await.unwrap();
        assert_eq!(
            history
                .iter()
                .filter(|e| e.lifetime == Some(Lifetime::DisplayChanged))
                .count(),
            4
        );
        assert_eq!(
            history
                .iter()
                .filter(|e| e.lifetime == Some(Lifetime::Active))
                .count(),
            2
        );
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn viewer_destroy_is_one_off_and_cannot_outlive_intervening_input() {
        let (_dir, owner, state, link) = scoped(true);
        let package = "org.example.calculator";
        let (_, _, mut vd) = crate::actuation::tests::test_display();
        vd.owner = state.identity_scope.clone();
        vd.foreground_pkg = Some(package.into());
        owner.insert_vd_entry(vd).unwrap();
        let control = link.commit(&state).unwrap();
        let confirm = async {
            let answer = pending(&owner, true).await;
            assert_eq!(owner.approval_list()[0]["operation"]["kind"], "viewer");
            owner.resolve_approval(answer).await.unwrap();
        };
        tokio::join!(
            link.viewer(&state, Some(package), &[Capability::Swipe], false, &control),
            confirm
        )
        .0
        .unwrap();

        let (_, stream, _) = state.register_vd_stream(7);
        for interaction in ["touch", "lock", "other MCP write", "unchanged"] {
            let before = state.active_vd(7).unwrap();
            let change = before.prepare_change().unwrap();
            let commit = link.commit(&state).unwrap();
            let approve = async {
                let answer = pending(&owner, true).await;
                let operation = &owner.approval_list()[0]["operation"];
                assert_eq!(operation["kind"], "once");
                assert_eq!(operation["tool"], "destroy");
                assert_eq!(operation["viewer"], true);
                if interaction == "touch" {
                    owner.record_human_input(7).unwrap();
                    owner.release_human_yield(7).unwrap();
                } else if interaction == "lock" {
                    owner.set_vd_human_lock(7, true).unwrap();
                    owner.set_vd_human_lock(7, false).unwrap();
                } else if interaction == "other MCP write" {
                    let mut other = crate::actuation::InputIntent::observe(&state, 7).unwrap();
                    drop(other.commit(&state).unwrap());
                }
                owner.resolve_approval(answer).await.unwrap();
            };
            tokio::join!(
                link.viewer(
                    &state,
                    Some(package),
                    &[Capability::Destroy],
                    false,
                    &commit
                ),
                approve
            )
            .0
            .unwrap();
            let result = state
                .destroy_authorized(
                    change,
                    crate::state::VdCloseReason::DismissedByUser,
                    &commit,
                )
                .await;
            if interaction == "unchanged" {
                assert!(result.unwrap().0);
                assert!(stream.is_cancelled());
            } else {
                assert_eq!(result.unwrap_err().to_string(), "DISPLAY_CHANGED");
                assert!(state.is_active_vd(7));
                assert!(!stream.is_cancelled());
            }
        }
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn watching_with_act_certificate_grants_no_input_or_mcp_control() {
        let (_dir, owner, state, _) = scoped(false);
        let mut list = AllowedClients::load(&state.paths.allowed_clients_path).unwrap();
        for leaf in &mut list.clients {
            let p = &mut leaf.policy;
            p.permissions = Some(phone_mcp_core::permissions::Permissions {
                viewer: DisplayAccess::View,
                ..phone_mcp_core::permissions::Permissions::closed()
            });
            p.approval = AgentApproval::ReadOnly;
            p.acknowledge = Some(false);
            p.display_access = Some(DisplayAccess::View);
            p.validate().unwrap();
        }
        list.save(&state.paths.allowed_clients_path).unwrap();
        for c in list.clients {
            let act = c.role == ClientRole::Act;
            let link = ConnectionPermit::new(CancellationToken::new(), Some(c));
            assert_eq!(link.can_watch(&state), act);
            assert!(link.check(&state).is_err());
            assert!(
                link.viewer(
                    &state,
                    Some("org.example.clock"),
                    &[Capability::Key],
                    false,
                    &state.act_commit(link.stop.clone()).unwrap()
                )
                .await
                .is_err()
            );
        }
        assert!(owner.approval_list().is_empty());
        owner.store.shutdown();
    }
    #[test]
    fn only_a_dedicated_renewal_can_finish_after_pin_replacement() {
        let (_tmp, _owner, _scoped, mut permit) = setup(AgentApproval::Phone);
        let old = Arc::make_mut(permit.client.as_mut().unwrap());
        old.policy.auto_renew = true;
        let mut new = old.clone();
        new.enrollment_id = Some(old.act_pin.clone());
        new.sha384 = "ab".repeat(48);
        new.act_pin = new.sha384.clone();
        let mut current = AllowedClients {
            clients: vec![new],
            ..Default::default()
        };
        let ordinary = ConnectionPermit::new(CancellationToken::new(), Some(old.clone()));
        assert!(ordinary.admit_request(false) && ordinary.admit_request(false));
        assert!(!ordinary.admit_request(true));
        assert!(!ordinary.can_finish_renewal(&current));
        let other_stream = permit.clone();
        assert!(permit.admit_request(true));
        assert!(!other_stream.admit_request(false) && !other_stream.admit_request(true));
        assert!(!permit.can_finish_renewal(&current));
        permit.begin_renewal().unwrap();
        assert!(other_stream.can_finish_renewal(&current));
        assert!(!other_stream.admit_request(false) && !other_stream.admit_request(true));
        current.clients[0].policy.auto_renew = false;
        assert!(!permit.can_finish_renewal(&current));
        current.clients[0].policy.auto_renew = true;
        current.clients[0].enrollment_id = None;
        assert!(!permit.can_finish_renewal(&current));
        current.clients.clear();
        assert!(!permit.can_finish_renewal(&current));
    }

    async fn pending(owner: &DaemonState, allow: bool) -> Decision {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(item) = owner.approval_list().first() {
                    return Decision {
                        request: item["request"].as_str().unwrap().into(),
                        sha384: item["sha384"].as_str().unwrap().into(),
                        allow,
                        notification_once: false,
                        source: Some(Source::Manager),
                        duration: None,
                        actions: None,
                    };
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn transient_pki_contention_rechecks_lock_and_consumes_only_once() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let confirm = async {
            let mut wrong = pending(&owner, true).await;
            assert!(agent.approval_pending());
            assert!(connection.clone().waiting_for_owner(&agent));
            let sibling = ConnectionPermit::new(
                CancellationToken::new(),
                connection.client.as_deref().cloned(),
            );
            assert!(!sibling.waiting_for_owner(&agent));
            assert!(!connection.waiting_for_owner(&owner));
            assert!(!owner.approval_pending());
            assert!(
                !owner
                    .for_identity(Some("unrelated".into()))
                    .approval_pending()
            );
            wrong.notification_once = true;
            assert!(owner.resolve_approval(wrong).await.is_err());
            let answer = pending(&owner, true).await;
            let retry = pending(&owner, true).await;
            let replay = pending(&owner, true).await;
            let dir = fs::File::open(&owner.paths.pki_dir).unwrap();
            dir.try_lock().unwrap();
            let calls = std::sync::atomic::AtomicUsize::new(0);
            let locked = async || calls.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0;
            assert_eq!(
                owner
                    .resolve_approval_checked(answer, locked)
                    .await
                    .unwrap_err()
                    .to_string(),
                "PHONE_LOCKED"
            );
            let (result, ()) = tokio::join!(owner.resolve_approval(retry), async {
                tokio::time::sleep(Duration::from_millis(15)).await;
                dir.unlock().unwrap();
            });
            result.unwrap();
            assert!(owner.resolve_approval(replay).await.is_err());
        };
        let (ok, ()) = tokio::join!(connection.authorize_viewer(&agent), confirm);
        ok.unwrap();
        assert!(!connection.waiting_for_owner(&agent));
    }

    #[test]
    fn quick_approval_is_only_for_chat_outbound_actions() {
        let tap = |package: &str, keyword: &str, long_press_ms| {
            Operation::Tap {
                package: package.into(),
                keyword: Some(keyword.into()),
                display_id: 7,
                x: 1,
                y: 1,
                long_press_ms,
            }
            .allow_once()
        };
        assert!(tap("com.tencent.mm", "Send", None));
        assert!(
            !Operation::DoubleTap {
                package: "com.tencent.mm".into(),
                display_id: 7,
                x: 1,
                y: 1,
                keyword: Some("Send".into())
            }
            .allow_once()
        );
        assert!(!tap("com.tencent.mm", "支付", None));
        assert!(!tap("com.tencent.mm", "send", Some(800)));
        assert!(!tap("com.taobao.taobao", "reply", None));
    }

    #[tokio::test]
    async fn session_is_bound_to_transport_and_signed_mcp_session() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let confirm = async {
            let answer = pending(&owner, true).await;
            let mut wrong = pending(&owner, true).await;
            wrong.sha384 = "00".repeat(48);
            assert!(owner.resolve_approval(wrong).await.is_err());
            let replay = pending(&owner, true).await;
            owner.resolve_approval(answer).await.unwrap();
            assert!(owner.resolve_approval(replay).await.is_err());
        };
        let (ok, _) = tokio::join!(
            connection.authorize_tool(&agent, Some(b"session1"), "tap"),
            confirm
        );
        ok.unwrap();
        connection
            .authorize_tool(&agent, Some(b"session1"), "swipe")
            .await
            .unwrap();
        let other = ConnectionPermit::new(
            CancellationToken::new(),
            connection.client.as_deref().cloned(),
        );
        for (c, id) in [(&connection, "session2"), (&other, "session1")] {
            let (result, _) = tokio::join!(
                c.authorize_tool(&agent, Some(id.as_bytes()), "tap"),
                async {
                    owner
                        .resolve_approval(pending(&owner, false).await)
                        .await
                        .unwrap();
                }
            );
            assert!(result.unwrap_err().to_string().contains("DECLINED"));
        }
        assert!(owner.approval_list().is_empty());
        owner.store.shutdown();
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn enrollment_hint_is_manager_only_and_independent_of_operations() {
        use phone_mcp_core::types::PeerRole;
        use tokio::sync::mpsc::unbounded_channel;
        let (_tmp, owner, agent, _connection) = setup(AgentApproval::Phone);
        let (tx, mut manager) = unbounded_channel();
        owner.set_peer_push_tx(PeerRole::Bridge, Some(tx));
        let (tx, mut display) = unbounded_channel();
        owner.set_peer_push_tx(PeerRole::VdHost, Some(tx));
        for (pending, reconnect) in [(true, false), (true, true), (false, false)] {
            owner.set_pairing_pending(pending);
            if reconnect {
                assert!(manager.try_recv().is_err());
                owner.approvals_changed();
            }
            let IpcMessage::ApprovalChanged {
                operations,
                pairing_pending,
            } = manager.try_recv().unwrap()
            else {
                panic!("expected Manager snapshot")
            };
            assert_eq!(pairing_pending, pending);
            assert!(operations.is_empty());
            assert!(owner.approval_list().is_empty());
            assert!(!agent.approval_pending());
            assert!(display.try_recv().is_err());
        }
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn only_manager_receives_prompts_and_expiry_or_pause_requires_a_new_decision() {
        use phone_mcp_core::types::PeerRole;
        use tokio::sync::mpsc::unbounded_channel;
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let (tx, mut manager) = unbounded_channel();
        owner.set_peer_push_tx(PeerRole::Bridge, Some(tx));
        let (tx, mut display) = unbounded_channel();
        owner.set_peer_push_tx(PeerRole::VdHost, Some(tx));

        let mut previous = None;
        for i in 0..3 {
            let approve = async {
                let IpcMessage::ApprovalChanged {
                    operations,
                    pairing_pending: false,
                } = manager.recv().await.unwrap()
                else {
                    panic!("missing approval event")
                };
                assert_eq!(operations.len(), 1);
                let answer = pending(&owner, true).await;
                assert_eq!(operations[0]["request"], answer.request);
                if let Some(stale) = previous.take() {
                    assert!(owner.resolve_approval(stale).await.is_err());
                }
                previous = Some(pending(&owner, true).await);
                owner.resolve_approval(answer).await.unwrap();
            };
            let call = connection.authorize_tool(&agent, Some(b"same"), "swipe");
            let (result, _) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(call, approve)
            })
            .await
            .unwrap();
            result.unwrap();
            assert!(
                matches!(manager.try_recv(), Ok(IpcMessage::ApprovalChanged { operations, pairing_pending: false }) if operations.is_empty())
            );
            assert!(display.try_recv().is_err());
            if i == 0 {
                tokio::time::advance(Duration::from_secs(600)).await;
            } else if i == 1 {
                for paused in [true, false] {
                    owner
                        .update_kill_switch(|mut policy| {
                            policy.act_paused = paused;
                            policy
                        })
                        .unwrap();
                }
            }
        }
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn risk_has_no_cache_and_disconnect_expires_the_original_prompt() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::AllowedApps);
        connection
            .authorize_tool(&agent, Some(b"one"), "tap")
            .await
            .unwrap();
        for allow in [true, false] {
            let op = Operation::Tap {
                package: "org.example.calculator".into(),
                display_id: 12,
                x: 3,
                y: 5,
                keyword: None,
                long_press_ms: None,
            };
            let (result, _) = tokio::join!(connection.single(&agent, op), async {
                let answer = pending(&owner, allow).await;
                assert_eq!(owner.approval_list()[0]["operation"]["kind"], "tap");
                owner.resolve_approval(answer).await.unwrap();
            });
            assert_eq!(result.is_ok(), allow);
        }
        let (result, late) = tokio::join!(connection.authorize_viewer(&agent), async {
            let late = pending(&owner, true).await;
            connection.stop.cancel();
            late
        });
        assert!(result.is_err());
        assert!(owner.resolve_approval(late).await.is_err());
        assert!(owner.approval_list().is_empty());
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn viewer_and_mcp_grants_are_independent_and_only_decisions_are_recorded() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let decide = async |allow| {
            owner
                .resolve_approval(pending(&owner, allow).await)
                .await
                .unwrap()
        };
        let mcp = || connection.authorize_tool(&agent, Some(b"isolated-session"), "swipe");
        tokio::join!(mcp(), decide(true)).0.unwrap();
        mcp().await.unwrap();
        assert!(
            tokio::join!(connection.authorize_viewer(&agent), decide(false))
                .0
                .is_err()
        );
        mcp().await.unwrap();
        tokio::join!(connection.authorize_viewer(&agent), async {
            let answer = pending(&owner, true).await;
            mcp().await.unwrap();
            owner.resolve_approval(answer).await.unwrap();
        })
        .0
        .unwrap();
        connection.authorize_viewer(&agent).await.unwrap();
        mcp().await.unwrap();
        let new_session = connection.authorize_tool(&agent, Some(b"next-session"), "tap");
        assert!(tokio::join!(new_session, decide(false)).0.is_err());
        connection.authorize_viewer(&agent).await.unwrap();
        mcp().await.unwrap();
        let rows =
            serde_json::to_value(owner.store.approval_history(false).await.unwrap()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 4);
        assert_eq!(rows[0]["outcome"], "denied");
        assert_eq!(rows[0]["action"]["kind"], "session");
        assert_eq!(rows[1]["outcome"], "allowed");
        assert_eq!(rows[1]["action"]["kind"], "viewer");
        assert_eq!(rows[2]["outcome"], "denied");
        assert_eq!(rows[3]["action"]["tool"], "swipe");
        assert!(!rows.to_string().contains("isolated-session"));
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn expired_session_prompts_again_even_if_active_and_rejects_first_button() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let request = || connection.authorize_tool(&agent, Some(b"same"), "tap");
        let (first, stale) = tokio::join!(request(), async {
            let old = pending(&owner, true).await;
            owner
                .resolve_approval(pending(&owner, true).await)
                .await
                .unwrap();
            old
        });
        first.unwrap();
        let status = |id: &[u8]| connection.mcp_grant_status(&agent, id);
        assert_eq!(status(b"same").as_deref(), Some("600"));
        assert_eq!(status(b"other").as_deref(), Some("inactive"));
        assert!(status(b"").is_none());
        tokio::time::advance(Duration::from_secs(599)).await;
        assert_eq!(status(b"same").as_deref(), Some("1"));
        request().await.unwrap();
        assert!(owner.approval_list().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        assert_eq!(status(b"same").as_deref(), Some("inactive"));
        let (second, ()) = tokio::join!(request(), async {
            let current = pending(&owner, true).await;
            assert!(status(b"same").is_none());
            assert_ne!(current.request, stale.request);
            assert!(owner.resolve_approval(stale).await.is_err());
            assert!(agent.approval_pending());
            owner.resolve_approval(current).await.unwrap();
        });
        second.unwrap();
        assert!(!agent.approval_pending());
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn owner_picks_a_fixed_session_deadline_and_only_valid_choices_consume_the_card() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let tool = || connection.authorize_tool(&agent, Some(b"same"), "tap");
        let (result, ()) = tokio::join!(tool(), async {
            let mut answer = pending(&owner, true).await;
            let options = &owner.approval_list()[0]["duration_options"];
            assert_eq!(options[0]["minutes"], 10);
            assert_eq!(options[6], "until_disconnect");
            for minutes in [0, 11, u16::MAX] {
                let mut invalid = pending(&owner, true).await;
                invalid.duration = Some(GrantDuration::Minutes(minutes));
                assert!(owner.resolve_approval(invalid).await.is_err());
            }
            let mut deny = pending(&owner, false).await;
            deny.duration = Some(GrantDuration::UntilDisconnect);
            assert!(owner.resolve_approval(deny).await.is_err());
            answer.duration = Some(serde_json::from_value(options[1].clone()).unwrap());
            owner.resolve_approval(answer).await.unwrap();
        });
        result.unwrap();
        tokio::time::advance(Duration::from_secs(1799)).await;
        tool().await.unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        let (result, ()) = tokio::join!(tool(), async {
            owner
                .resolve_approval(pending(&owner, false).await)
                .await
                .unwrap();
        });
        assert!(result.unwrap_err().to_string().contains("DECLINED"));
        let rows =
            serde_json::to_value(owner.store.approval_history(false).await.unwrap()).unwrap();
        assert_eq!(rows[1]["duration"]["minutes"], 30);
        assert!(rows[0].get("duration").is_none());
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn unlimited_is_local_to_the_approved_connection_session_and_policy() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let tool = || connection.authorize_tool(&agent, Some(b"same"), "tap");
        let decide = async |allow: bool| {
            let mut answer = pending(&owner, allow).await;
            answer.duration = allow.then_some(GrantDuration::UntilDisconnect);
            owner.resolve_approval(answer).await.unwrap();
        };
        tokio::join!(tool(), decide(true)).0.unwrap();
        tokio::time::advance(Duration::from_secs(7 * 86400)).await;
        tool().await.unwrap();
        assert_eq!(
            connection.mcp_grant_status(&agent, b"same").as_deref(),
            Some("until-disconnect")
        );
        let other = ConnectionPermit::new(
            CancellationToken::new(),
            connection.client.as_deref().cloned(),
        );
        for (conn, session) in [(&connection, "new"), (&other, "same")] {
            assert_eq!(
                conn.mcp_grant_status(&agent, session.as_bytes()).as_deref(),
                Some("inactive")
            );
            let call = conn.authorize_tool(&agent, Some(session.as_bytes()), "tap");
            assert!(tokio::join!(call, decide(false)).0.is_err());
        }
        assert!(
            tokio::join!(connection.authorize_viewer(&agent), decide(false))
                .0
                .is_err()
        );
        let sensitive = Operation::Input {
            package: "com.tencent.mm".into(),
            display_id: 7,
            submit: true,
            clear_first: false,
            characters: 2,
        };
        let (denied, ()) = tokio::join!(connection.single(&agent, sensitive), async {
            let mut wrong = pending(&owner, true).await;
            assert!(owner.approval_list()[0].get("duration_options").is_none());
            wrong.notification_once = true;
            wrong.duration = Some(GrantDuration::UntilDisconnect);
            assert!(owner.resolve_approval(wrong).await.is_err());
            decide(false).await;
        });
        assert!(denied.is_err());
        tool().await.unwrap();
        for paused in [true, false] {
            owner
                .update_kill_switch(|mut s| {
                    s.act_paused = paused;
                    s
                })
                .unwrap();
        }
        assert!(tokio::join!(tool(), decide(false)).0.is_err());
        tokio::join!(connection.authorize_viewer(&agent), decide(true))
            .0
            .unwrap();
        tokio::time::advance(Duration::from_secs(86400)).await;
        connection.authorize_viewer(&agent).await.unwrap();
        connection.stop.cancel();
        assert!(connection.authorize_viewer(&agent).await.is_err());
        let rows =
            serde_json::to_value(owner.store.approval_history(false).await.unwrap()).unwrap();
        assert_eq!(rows[0]["duration"], "until_disconnect");
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn unanswered_request_expires_without_manager_and_can_never_be_replayed() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let (result, late) =
            tokio::join!(connection.authorize_viewer(&agent), pending(&owner, true));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("PHONE_APPROVAL_TIMEOUT")
        );
        assert!(owner.resolve_approval(late).await.is_err());
        assert!(owner.approval_list().is_empty());
        let rows = owner.store.approval_history(false).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert!(matches!(rows[0].outcome, Outcome::TimedOut));
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn sensitive_requests_cancel_on_pause_or_disconnect_and_never_persist_arguments() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::AllowedApps);
        for pause in [true, false] {
            let op = Operation::Tap {
                package: "org.example.private".into(),
                display_id: 12,
                x: 43,
                y: 52,
                keyword: Some("test-secret".into()),
                long_press_ms: None,
            };
            let (result, stale) = tokio::join!(connection.single(&agent, op), async {
                let stale = pending(&owner, true).await;
                if pause {
                    owner
                        .update_kill_switch(|mut p| {
                            p.act_paused = true;
                            p
                        })
                        .unwrap();
                } else {
                    connection.stop.cancel();
                }
                stale
            });
            assert!(result.is_err());
            assert!(owner.resolve_approval(stale).await.is_err());
            assert!(owner.approval_list().is_empty());
            owner
                .update_kill_switch(|mut p| {
                    p.act_paused = false;
                    p
                })
                .unwrap();
        }
        let rows =
            serde_json::to_value(owner.store.approval_history(false).await.unwrap()).unwrap();
        assert_eq!(rows.as_array().unwrap().len(), 2);
        assert_eq!(rows[0]["outcome"], "cancelled");
        assert_eq!(rows[0]["action"], serde_json::json!({"kind":"tap"}));
        assert_eq!(rows[0]["fingerprint"], "23".repeat(6));
        assert!(rows[0].get("request").is_none());
        assert!(!rows.to_string().contains("test-secret"));
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn revocation_invalidates_cached_mcp_and_viewer_grants_immediately() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let approve = async || {
            owner
                .resolve_approval(pending(&owner, true).await)
                .await
                .unwrap();
        };
        let mcp = || connection.authorize_tool(&agent, Some(b"session"), "tap");
        let viewer = || connection.authorize_viewer(&agent);
        tokio::join!(mcp(), approve()).0.unwrap();
        tokio::join!(viewer(), approve()).0.unwrap();

        // No disconnect or expiry. The next use of either grant must recheck the live pins.
        AllowedClients::default()
            .save(&owner.paths.allowed_clients_path)
            .unwrap();
        for result in [mcp().await, viewer().await] {
            assert_eq!(
                result.unwrap_err().to_string(),
                "AGENT_AUTHORIZATION_CHANGED"
            );
        }
        assert!(owner.approval_list().is_empty());
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn one_transport_at_a_time_and_private_lifetime_history() {
        let (_tmp, owner, agent, first) = setup(AgentApproval::Phone);
        let client = first.client.as_deref().unwrap();
        let pin = &client.sha384;
        let second = ConnectionPermit::new(CancellationToken::new(), Some(client.clone()));
        let third = ConnectionPermit::new(CancellationToken::new(), Some(client.clone()));
        let allow = async |source| {
            let mut answer = pending(&owner, true).await;
            answer.source = Some(source);
            owner.resolve_approval(answer).await.unwrap();
        };
        let rows = || {
            owner.list_temporary_grants().unwrap()["connections"]
                .as_array()
                .unwrap()
                .clone()
        };
        assert!(agent.list_temporary_grants().is_err());
        tokio::join!(
            first.authorize_tool(&agent, Some(b"private-session"), "tap"),
            allow(Source::Notification)
        )
        .0
        .unwrap();
        let stale = rows()[0]["handle"].as_str().unwrap().to_string();
        tokio::join!(first.authorize_viewer(&agent), allow(Source::Manager))
            .0
            .unwrap();
        tokio::join!(second.authorize_viewer(&agent), allow(Source::Manager))
            .0
            .unwrap();
        tokio::join!(
            third.authorize_tool(&agent, Some(b"separate"), "tap"),
            allow(Source::Manager)
        )
        .0
        .unwrap();
        let list = rows();
        assert_eq!(list.len(), 3);
        assert_eq!(owner.temporary_grants(pin)["connections"], list.len());
        assert_eq!(list[0]["grants"].as_array().unwrap().len(), 2);
        assert!(
            !serde_json::to_string(&list)
                .unwrap()
                .contains("private-session")
        );
        let handle = list[0]["handle"].as_str().unwrap();
        assert!(agent.end_temporary_connection(pin, handle).is_err());
        assert!(owner.end_temporary_connection(pin, "").is_err());
        assert!(owner.end_temporary_connection(pin, &stale).is_err());
        assert!(
            owner
                .end_temporary_connection(&"12".repeat(48), handle)
                .is_err()
        );
        assert!(!first.stop.is_cancelled());
        owner.end_temporary_connection(pin, handle).unwrap();
        assert!(owner.end_temporary_connection(pin, handle).is_err());
        assert!(
            first.stop.is_cancelled() && !second.stop.is_cancelled() && !third.stop.is_cancelled()
        );
        assert_eq!(rows().len(), 2);
        second.stop.cancel();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(601)).await;
        tokio::task::yield_now().await;
        assert!(rows().is_empty());
        let history = owner.store.approval_history(false).await.unwrap();
        assert_eq!(history.len(), 4);
        assert_eq!(history[3].source, Some(Source::Notification));
        assert_eq!(history[1].source, Some(Source::Manager));
        assert_eq!(history[3].lifetime, Some(Lifetime::EndedByOwner));
        assert_eq!(history[2].lifetime, Some(Lifetime::EndedByOwner));
        assert_eq!(history[1].lifetime, Some(Lifetime::Disconnected));
        assert_eq!(history[0].lifetime, Some(Lifetime::Expired));
        let json = serde_json::to_string(&history).unwrap();
        assert!(
            !json.contains(handle) && !json.contains("private-session") && !json.contains("marker")
        );
        current(&owner.paths, client).unwrap();
        owner.store.shutdown();
    }

    #[tokio::test(start_paused = true)]
    async fn ending_temporary_access_is_pin_scoped_and_preserves_pairing() {
        let (_tmp, owner, agent, mcp) = setup(AgentApproval::Phone);
        let client = mcp.client.as_deref().unwrap();
        let pin = &client.sha384;
        let viewer = ConnectionPermit::new(CancellationToken::new(), Some(client.clone()));
        let mut second = client.clone();
        second.sha384 = "67".repeat(48);
        second.act_pin = second.sha384.clone();
        second.label = "other".into();
        let mut clients = AllowedClients::load(&owner.paths.allowed_clients_path).unwrap();
        let mut reader = second.clone();
        reader.role = ClientRole::Readonly;
        reader.sha384 = "89".repeat(48);
        clients.clients.extend([second.clone(), reader]);
        clients.save(&owner.paths.allowed_clients_path).unwrap();
        let other = owner.for_identity(Some(second.scope().to_owned()));
        let second = ConnectionPermit::new(CancellationToken::new(), Some(second));
        let approve = async |duration| {
            let mut answer = pending(&owner, true).await;
            answer.duration = duration;
            owner.resolve_approval(answer).await.unwrap();
        };
        tokio::join!(viewer.authorize_viewer(&agent), approve(None))
            .0
            .unwrap();
        assert_eq!(owner.temporary_grants(pin)["max_seconds"], 600);
        tokio::join!(
            mcp.authorize_tool(&agent, Some(b"mcp"), "tap"),
            approve(Some(GrantDuration::UntilDisconnect))
        )
        .0
        .unwrap();
        tokio::join!(
            second.authorize_tool(&other, Some(b"other"), "tap"),
            approve(None)
        )
        .0
        .unwrap();
        assert_eq!(
            owner.temporary_grants(pin),
            serde_json::json!({"mcp":1,"viewer":1,"connections":2,"max_seconds":null})
        );
        assert!(agent.end_temporary_grants(pin).is_err());
        assert!(owner.end_temporary_grants(&"45".repeat(48)).is_err());
        assert!(!mcp.stop.is_cancelled() && !viewer.stop.is_cancelled());
        owner.end_temporary_grants(pin).unwrap();
        assert!(mcp.stop.is_cancelled() && viewer.stop.is_cancelled());
        assert_eq!(owner.temporary_grants(pin)["mcp"], 0);
        assert_eq!(owner.temporary_grants(pin)["viewer"], 0);
        current(&owner.paths, client).unwrap();
        second
            .authorize_tool(&other, Some(b"other"), "tap")
            .await
            .unwrap();
        tokio::time::advance(Duration::from_secs(601)).await;
        assert_eq!(owner.temporary_grants(&"67".repeat(48))["mcp"], 0);
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn provisioning_selects_phone_approval_even_before_manager_reconnects() {
        let (_tmp, owner, mut agent, link) = setup(AgentApproval::Client);
        agent.mode = RuntimeMode::Shell;
        assert_eq!(link.approval(&agent), AgentApproval::Client);
        assert!(!agent.supports_help());
        agent.shell_manager_uid = Some(10041);
        assert_eq!(link.approval(&agent), AgentApproval::Phone);
        assert!(agent.supports_help());
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn a_progress_only_grant_cannot_authorize_a_display() {
        use phone_mcp_core::config::DisplayAccess;
        let (_tmp, owner, agent, _) = setup(AgentApproval::Client);
        let mut clients = AllowedClients::load(&owner.paths.allowed_clients_path).unwrap();
        for c in &mut clients.clients {
            c.policy.display_access = Some(DisplayAccess::Off);
            c.policy.acknowledge = Some(true);
            c.policy.shared_threads = vec![format!("c_{}", "b".repeat(32))];
        }
        clients.save(&owner.paths.allowed_clients_path).unwrap();
        let link =
            ConnectionPermit::new(CancellationToken::new(), Some(clients.clients[0].clone()));
        assert_eq!(link.approval(&agent), AgentApproval::Phone);
        assert!(!agent.can_view_displays());
        assert!(!link.controls_display());
        let (allowed, _) = tokio::join!(
            link.authorize_tool(&agent, Some(b"s"), "ack_shared_messages"),
            async {
                let answer = pending(&owner, true).await;
                owner.resolve_approval(answer).await.unwrap();
            }
        );
        allowed.unwrap();
        assert!(
            link.authorize_tool(&agent, Some(b"s"), "tap")
                .await
                .is_err()
        );
        assert!(link.authorize_viewer(&agent).await.is_err());
        for c in &mut clients.clients {
            c.policy.display_access = Some(DisplayAccess::View);
            c.policy.acknowledge = Some(false);
        }
        clients.save(&owner.paths.allowed_clients_path).unwrap();
        assert!(link.check(&agent).is_err());
        assert!(agent.can_view_displays());
        let view =
            ConnectionPermit::new(CancellationToken::new(), Some(clients.clients[0].clone()));
        assert!(view.check(&agent).is_err());
        owner.store.shutdown();
    }

    #[tokio::test]
    async fn denied_modes_revocation_and_expired_decisions_fail_closed() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let mut no_apps = IdentityPolicy {
            approval: AgentApproval::AllowedApps,
            ..Default::default()
        };
        assert!(no_apps.validate().is_err());
        no_apps.packages = Some(vec![]);
        assert!(no_apps.validate().is_err());
        assert_eq!(
            serde_json::from_str::<IdentityPolicy>("{}")
                .unwrap()
                .approval,
            AgentApproval::Client
        );
        let (result, _) = tokio::join!(connection.authorize_viewer(&agent), async {
            let expired = pending(&owner, true).await;
            owner
                .approvals
                .pending
                .lock()
                .get_mut(&expired.request)
                .unwrap()
                .expires = Instant::now();
            assert!(owner.resolve_approval(expired).await.is_err());
            connection.stop.cancel();
        });
        assert!(result.is_err());
        let original = ConnectionPermit::new(
            CancellationToken::new(),
            connection.client.as_deref().cloned(),
        );
        let (result, _) = tokio::join!(
            original.authorize_tool(&agent, Some(b"one"), "tap"),
            async {
                let answer = pending(&owner, true).await;
                let mut clients = AllowedClients::load(&owner.paths.allowed_clients_path).unwrap();
                for entry in &mut clients.clients {
                    entry.policy.approval = AgentApproval::ReadOnly
                }
                clients.save(&owner.paths.allowed_clients_path).unwrap();
                assert!(owner.resolve_approval(answer).await.is_err());
                let reader = ConnectionPermit::new(
                    CancellationToken::new(),
                    Some(clients.clients.remove(0)),
                );
                assert!(reader.authorize_viewer(&agent).await.is_err());
                assert!(
                    reader
                        .authorize_tool(&agent, Some(b"two"), "tap")
                        .await
                        .is_err()
                );
                original.stop.cancel();
            }
        );
        assert!(result.is_err());
        assert!(owner.approval_list().is_empty());
        owner.store.shutdown();
    }
}
