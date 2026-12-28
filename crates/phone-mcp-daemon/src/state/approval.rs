//! Root Manager decisions. Every request lives only as long as its waiting
//! operation. A decision cannot be carried to another connection or operation.
use super::{DaemonState, now_epoch_ms};
use crate::storage::approval_history::{Action, Entry, Outcome};
use anyhow::{Context, Result, ensure};
use parking_lot::Mutex;
use phone_mcp_core::{
    config::{AgentApproval, AllowedClientEntry, AllowedClients, ModePaths},
    ipc::IpcMessage,
    pqc::{hex_encode, parse_sha384_hex, random_bytes, sha384},
    types::{ClientRole, RuntimeMode},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, sync::Arc, time::Duration};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    time::Instant,
};
use tokio_util::sync::CancellationToken;

const DECISION_TIMEOUT: Duration = Duration::from_secs(55);
const GRANT_LIFETIME: Duration = Duration::from_secs(600);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Session {
    Mcp([u8; 48]),
    Viewer,
}

struct Grant {
    session: Session,
    until: Instant,
    policy: CancellationToken,
}

/// Created once per authenticated TCP connection. The MCP router survives
/// reconnects, so grants must never live in the router or be keyed by name.
#[derive(Clone)]
pub(crate) struct ConnectionPermit {
    pub stop: CancellationToken,
    pub(super) client: Option<Arc<AllowedClientEntry>>,
    mcp_grant: Arc<AsyncMutex<Option<Grant>>>,
    viewer_grant: Arc<AsyncMutex<Option<Grant>>>,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Operation {
    Session {
        tool: String,
    },
    Viewer,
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
    fn display(&self) -> Option<u32> {
        match self {
            Self::Session { .. } | Self::Viewer => None,
            Self::Tap { display_id, .. }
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
    expires: Instant,
    response: oneshot::Sender<bool>,
}

#[derive(Default)]
pub(super) struct Queue(Mutex<BTreeMap<String, Pending>>);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Decision {
    request: String,
    sha384: String,
    allow: bool,
    #[serde(default)]
    notification_once: bool,
}

pub(super) fn current(paths: &ModePaths, client: &AllowedClientEntry) -> Result<()> {
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        client.role == ClientRole::Act
            && client.scope().is_some()
            && clients.find_by_sha384(&parse_sha384_hex(&client.sha384)?) == Some(client),
        "AGENT_AUTHORIZATION_CHANGED"
    );
    Ok(())
}

impl Queue {
    fn resolve_locked(&self, paths: &ModePaths, answer: Decision) -> Result<()> {
        let mut pending = self.0.lock();
        let request = pending.get(&answer.request).context("APPROVAL_EXPIRED")?;
        ensure!(request.client.sha384 == answer.sha384, "APPROVAL_MISMATCH");
        ensure!(
            !answer.notification_once || (answer.allow && request.operation.allow_once()),
            "APPROVAL_MISMATCH"
        );
        current(paths, &request.client)?;
        ensure!(Instant::now() < request.expires, "APPROVAL_EXPIRED");
        let request = pending
            .remove(&answer.request)
            .context("APPROVAL_EXPIRED")?;
        request
            .response
            .send(answer.allow)
            .map_err(|_| anyhow::anyhow!("APPROVAL_EXPIRED"))
    }
}

struct Waiting<'a> {
    state: &'a DaemonState,
    request: String,
    client: &'a AllowedClientEntry,
    action: Option<Action>,
    outcome: Outcome,
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.state.approvals.0.lock().remove(&self.request);
        // The future can be dropped on disconnect, pause, or MCP cancellation.
        // Record once, before publishing the new queue to the Manager.
        if let Some(action) = self.action.take() {
            self.state.store.record_approval(Entry {
                name: self.client.label.clone(),
                fingerprint: self.client.sha384.chars().take(12).collect(),
                at_ms: now_epoch_ms(),
                action,
                outcome: self.outcome,
            });
        }
        self.state.approvals_changed();
    }
}

impl DaemonState {
    /// A route can see only whether its own agent is awaiting the owner.
    pub(crate) fn approval_pending(&self) -> bool {
        let Some(scope) = self.agent_id.as_deref() else {
            return false;
        };
        let now = Instant::now();
        self.approvals
            .0
            .lock()
            .values()
            .any(|p| p.client.scope() == Some(scope) && p.expires > now && !p.response.is_closed())
    }

    pub(crate) fn approval_list(&self) -> Vec<serde_json::Value> {
        self.snapshot(&self.approvals.0.lock())
    }

    pub(super) fn withdraw_display_approvals(&self, id: u32) {
        self.approvals
            .0
            .lock()
            .retain(|_, p| p.operation.display() != Some(id));
    }

    fn snapshot(&self, queue: &BTreeMap<String, Pending>) -> Vec<serde_json::Value> {
        let now = Instant::now();
        queue
            .iter()
            .filter(|(_, p)| p.expires > now && !p.response.is_closed())
            .map(|(request, p)| {
                serde_json::json!({
                    "request":request, "name":p.client.label, "sha384":p.client.sha384,
                    "seconds":p.expires.saturating_duration_since(now).as_secs()+1,
                    "operation":p.operation, "allow_once":p.operation.allow_once(),
                })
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
            self.mode == RuntimeMode::Root && !self.is_agent(),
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
            match dir.try_lock() {
                Ok(()) => {
                    let result = self.approvals.resolve_locked(&self.paths, answer);
                    let _ = dir.unlock();
                    return result;
                }
                Err(fs::TryLockError::WouldBlock) => continue,
                Err(fs::TryLockError::Error(err)) => return Err(err.into()),
            }
        }
        anyhow::bail!("PKI_BUSY")
    }

    pub(crate) fn approvals_changed(&self) {
        // Serialize snapshots with queue mutations, including the initial
        // empty snapshot on reconnect. Only the signed Manager sees them.
        let queue = self.approvals.0.lock();
        if let Some(tx) = self.bridge_push_tx.read().as_ref() {
            let _ = tx.send(IpcMessage::ApprovalChanged {
                operations: self.snapshot(&queue),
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
        operation: Operation,
    ) -> Result<()> {
        ensure!(
            self.mode == RuntimeMode::Root
                && client.scope() == self.agent_id.as_deref()
                && client.policy.approval.uses_phone(),
            "PHONE_APPROVAL_UNAVAILABLE"
        );
        current(&self.paths, client)?;
        let request = hex_encode(random_bytes::<32>()?.as_ref());
        let expires = Instant::now() + DECISION_TIMEOUT;
        let (response, result) = oneshot::channel();
        // The router has already matched the tool against the registered tools.
        // Do not serialize Operation here: it may contain private UI details.
        let action = match &operation {
            Operation::Session { tool } => Action::Session { tool: tool.clone() },
            Operation::Viewer => Action::Viewer,
            Operation::Tap { .. } => Action::Tap,
            Operation::DoubleTap { .. } => Action::DoubleTap,
            Operation::Swipe { .. } => Action::Swipe,
            Operation::Input { .. } => Action::Input,
        };
        {
            let mut queue = self.approvals.0.lock();
            if let Some(id) = operation.display() {
                ensure!(!self.help_in_progress(id), "OWNER_ASSISTANCE");
            }
            ensure!(
                queue.len() < 16 && !queue.values().any(|p| p.client.sha384 == client.sha384),
                "PHONE_APPROVAL_PENDING: check Prism Manager"
            );
            queue.insert(
                request.clone(),
                Pending {
                    client: client.clone(),
                    operation,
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
        };
        self.approvals_changed();
        self.wake_approval_ui();
        let reply = tokio::time::timeout_at(expires, result).await;
        if reply.is_err() || Instant::now() >= expires {
            waiting.outcome = Outcome::TimedOut;
            anyhow::bail!(
                "PHONE_APPROVAL_TIMEOUT: open Prism Manager > Remote > Agents > Requests before trying again"
            );
        }
        if !reply?.context("PHONE_APPROVAL_CANCELLED")? {
            waiting.outcome = Outcome::Denied;
            anyhow::bail!("PHONE_APPROVAL_DECLINED: do not retry without owner permission");
        }
        current(&self.paths, client)?;
        waiting.outcome = Outcome::Allowed;
        Ok(())
    }
}

impl ConnectionPermit {
    pub(super) fn same_connection(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mcp_grant, &other.mcp_grant)
    }
    pub fn new(stop: CancellationToken, client: Option<AllowedClientEntry>) -> Self {
        Self {
            stop,
            client: client.map(Arc::new),
            mcp_grant: Default::default(),
            viewer_grant: Default::default(),
        }
    }

    pub fn approval(&self) -> AgentApproval {
        self.client
            .as_ref()
            .map(|c| c.policy.approval)
            .unwrap_or_default()
    }

    pub fn check(&self, state: &DaemonState) -> Result<()> {
        ensure!(!self.stop.is_cancelled(), "CLIENT_DISCONNECTED");
        if let Some(client) = &self.client {
            ensure!(
                state.agent_id.as_deref() == client.scope(),
                "AGENT_AUTHORIZATION_CHANGED"
            );
            current(&state.paths, client)?;
            ensure!(
                self.approval() != AgentApproval::ReadOnly,
                "AGENT_READ_ONLY"
            );
            ensure!(
                !self.approval().uses_phone() || state.mode == RuntimeMode::Root,
                "PHONE_APPROVAL_UNAVAILABLE"
            );
        } else {
            ensure!(!state.is_agent(), "AGENT_AUTHORIZATION_CHANGED");
        }
        Ok(())
    }

    pub async fn authorize_tool(
        &self,
        state: &DaemonState,
        session: Option<&[u8]>,
        tool: &str,
    ) -> Result<()> {
        self.check(state)?;
        if self.approval() != AgentApproval::Phone {
            return Ok(());
        }
        let id = session
            .filter(|s| !s.is_empty())
            .context("MISSING_MCP_SESSION")?;
        self.session(
            state,
            Session::Mcp(sha384(id)),
            Operation::Session {
                tool: tool.to_owned(),
            },
        )
        .await
    }

    /// Raw viewer input cannot claim to be a tool that passed the MCP risk checks.
    pub async fn authorize_viewer(&self, state: &DaemonState) -> Result<()> {
        self.check(state)?;
        if !self.approval().uses_phone() {
            return Ok(());
        }
        self.session(state, Session::Viewer, Operation::Viewer)
            .await
    }

    async fn session(
        &self,
        state: &DaemonState,
        session: Session,
        operation: Operation,
    ) -> Result<()> {
        let policy = state.act_permit()?;
        // Even on one multiplexed transport, a viewer prompt must neither
        // consume nor suspend an existing grant for an MCP session.
        let slot = match session {
            Session::Mcp(_) => &self.mcp_grant,
            Session::Viewer => &self.viewer_grant,
        };
        let mut grant = slot.try_lock().context("PHONE_APPROVAL_PENDING")?;
        if grant.as_ref().is_some_and(|g| {
            g.session == session && !g.policy.is_cancelled() && g.until > Instant::now()
        }) {
            return Ok(());
        }
        self.wait_for_owner(state, operation, &policy).await?;
        *grant = Some(Grant {
            session,
            until: Instant::now() + GRANT_LIFETIME,
            policy,
        });
        Ok(())
    }

    pub async fn single(&self, state: &DaemonState, operation: Operation) -> Result<()> {
        self.check(state)?;
        self.wait_for_owner(state, operation, &state.act_permit()?)
            .await
    }

    async fn wait_for_owner(
        &self,
        state: &DaemonState,
        operation: Operation,
        policy: &CancellationToken,
    ) -> Result<()> {
        tokio::select! {
            biased;
            _ = self.stop.cancelled() => anyhow::bail!("CLIENT_DISCONNECTED"),
            _ = policy.cancelled() => anyhow::bail!("ACT_PAUSED_BY_USER"),
            result = state.ask_owner(self.client.as_ref().context("AGENT_REQUIRED")?,operation) => result?,
        }
        ensure!(!policy.is_cancelled(), "ACT_PAUSED_BY_USER");
        self.check(state)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use phone_mcp_core::config::{AgentPolicy, DaemonConfig};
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
            agent_id: Some(pin.clone()),
            enrollment_id: None,
            expires_at: None,
            policy: AgentPolicy {
                approval,
                packages: Some(vec!["org.example.calculator".into()]),
                auto_renew: false,
                shared_threads: vec![],
            },
        };
        let mut reader = client.clone();
        reader.sha384 = "45".repeat(48);
        reader.role = ClientRole::Readonly;
        fs::write(owner.paths.pki_dir.join("authority.json"), b"{}").unwrap();
        AllowedClients {
            clients: vec![client.clone(), reader],
        }
        .save(&owner.paths.allowed_clients_path)
        .unwrap();
        let scoped = owner.for_agent(Some(pin));
        (
            tmp,
            owner,
            scoped,
            ConnectionPermit::new(CancellationToken::new(), Some(client)),
        )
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
                    };
                }
                tokio::task::yield_now().await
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
            assert!(!owner.approval_pending());
            assert!(!owner.for_agent(Some("unrelated".into())).approval_pending());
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

    #[tokio::test]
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
                let IpcMessage::ApprovalChanged { operations } = manager.recv().await.unwrap()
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
                matches!(manager.try_recv(), Ok(IpcMessage::ApprovalChanged { operations }) if operations.is_empty())
            );
            assert!(display.try_recv().is_err());
            if i == 0 {
                connection.mcp_grant.lock().await.as_mut().unwrap().until = Instant::now();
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
        tokio::time::advance(Duration::from_secs(599)).await;
        request().await.unwrap();
        assert!(owner.approval_list().is_empty());
        tokio::time::advance(Duration::from_secs(1)).await;
        let (second, ()) = tokio::join!(request(), async {
            let current = pending(&owner, true).await;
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
        AllowedClients { clients: vec![] }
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

    #[tokio::test]
    async fn denied_modes_revocation_and_expired_decisions_fail_closed() {
        let (_tmp, owner, agent, connection) = setup(AgentApproval::Phone);
        let mut no_apps = AgentPolicy {
            approval: AgentApproval::AllowedApps,
            ..Default::default()
        };
        assert!(no_apps.validate().is_err());
        no_apps.packages = Some(vec![]);
        assert!(no_apps.validate().is_err());
        assert_eq!(
            serde_json::from_str::<AgentPolicy>("{}").unwrap().approval,
            AgentApproval::Desktop
        );
        let (result, _) = tokio::join!(connection.authorize_viewer(&agent), async {
            let expired = pending(&owner, true).await;
            owner
                .approvals
                .0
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
