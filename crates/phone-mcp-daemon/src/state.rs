mod access;
pub(crate) mod approval;
pub(crate) mod assistance;
mod capture;
mod lockscreen;
mod reflow;
mod retention;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use parking_lot::{Mutex as SyncMutex, RwLock};
use phone_mcp_core::config::{DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::ipc::IpcMessage;
use phone_mcp_core::pqc::{
    PQC_KEX_NAME, PQC_SIG_NAME, hex_encode, random_bytes, write_secret_file,
};
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    CaptureRule, HealthStatus, KillSwitch, PeerRole, RuleAction, RuntimeMode, VdHandoff,
    VirtualDisplayInfo,
};
use regex::Regex;
#[allow(deprecated)]
use rmcp::model::{LoggingLevel, LoggingMessageNotificationParam};
use rmcp::service::{Peer, RoleServer};
use tokio::sync::{Mutex as AsyncMutex, Notify, broadcast, mpsc::UnboundedSender};
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::android::{AndroidBridge, ShellHelperEvent};
use crate::gate;
use crate::screen_tree::SnapshotCache;
use crate::storage::EventStore;

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_VIRTUAL_DISPLAYS: usize = 3;
pub const MAX_VD_TOMBSTONES: usize = 10;
pub const VD_IDLE_TIMEOUT_SECS: u64 = 600;
pub const HUMAN_YIELD_DURATION_MS: i64 = 5_000;
pub const DEFAULT_VD_NAME: &str = "default";
pub const DEFAULT_VD_WIDTH: u32 = 1080;
pub const DEFAULT_VD_HEIGHT: u32 = 2340;
pub const DEFAULT_VD_DPI: u32 = 440;
pub const MCP_VD_STATE_LOGGER: &str = "phone_mcp.vd_state";
const MAX_ACT_MCP_PEERS: usize = 32;
const VD_EVENTS_BROADCAST_CAP: usize = 64;
pub const VD_GATE_CACHE_TTL_MS: i64 = 1_500;

/// Reason an active `PMV1` hardware stream was cancelled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamStopReason {
    Replaced,
    SensitiveOrPaused,
    VdDestroyed,
}

struct ActiveVdStream {
    viewer: Option<approval::ConnectionPermit>,
    stream_id: u64,
    cancel: CancellationToken,
    stop_reason: Arc<SyncMutex<Option<StreamStopReason>>>,
}

/// Exact teardown cause recorded in the bounded recent-VD tombstone ring buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdCloseReason {
    IdleExpired,
    HandedOffToUser,
    DismissedByUser,
    ClosedByPause,
    LockscreenPolicyChanged,
    ExplicitDestroy,
}

/// Tombstone describing why a recently destroyed managed VirtualDisplay is no longer active.
#[derive(Debug, Clone)]
pub struct VdTombstone {
    owner: Option<String>,
    pub display_id: u32,
    pub name: String,
    pub foreground_pkg: Option<String>,
    pub reason: VdCloseReason,
    pub closed_at_ms: i64,
    handoff: Option<ManagedVdEntry>,
}

/// Resolve target `(width, height, dpi)` for `create_or_get_vd`:
/// - For a brand-new VD (`existing == None`), falls back omitted dimensions to `1080x2340@440`.
/// - For an existing same-name VD (including one dynamically resized to match a Bubble `SurfaceView`),
///   falls back omitted dimensions to the VD's current live dimensions so `create` is idempotent
///   and never destroys/recreates a Bubble-resized VD.
pub fn resolve_vd_create_dims(
    existing: Option<&ManagedVdEntry>,
    width: Option<u32>,
    height: Option<u32>,
    dpi: Option<u32>,
) -> (u32, u32, u32) {
    let base_w = existing.map(|e| e.width).unwrap_or(DEFAULT_VD_WIDTH);
    let base_h = existing.map(|e| e.height).unwrap_or(DEFAULT_VD_HEIGHT);
    let base_d = existing.map(|e| e.dpi).unwrap_or(DEFAULT_VD_DPI);
    (
        width.unwrap_or(base_w).clamp(240, 2160),
        height.unwrap_or(base_h).clamp(240, 4096),
        dpi.unwrap_or(base_d).clamp(120, 640),
    )
}

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct BridgeConnInfo {
    pub connected: bool,
    pub flavor: Option<String>,
    pub bridge_uid: Option<u32>,
    pub app_ver: Option<String>,
}

#[derive(Debug, Clone)]
pub struct CachedAppIcon {
    pub label: String,
    pub icon_sha256: String,
    pub icon_png_b64: String,
}

/// The turn is shared by all handles to this display, including other TLS sessions.
/// Keep the original turn alive until Android acknowledges the submitted input.
#[derive(Debug, Clone, Default)]
pub(crate) struct InputState {
    // Number of submitted agent writes. A second MCP connection cannot
    // resume a preflight across another connection's completed write.
    pub turn: Arc<AsyncMutex<u64>>,
    pub revision: u64,
    // Only temporary coordinate approvals subscribe. Closing the display
    // drops the sender. Ordinary input does not end a grant.
    tap_scope: tokio::sync::watch::Sender<()>,
    pub layout_id: Option<String>,
    pub layout: Arc<tokio::sync::RwLock<()>>,
    pub help: Option<Arc<assistance::Help>>,
    pub help_result: Option<&'static str>,
    pub completed_help: Option<[u8; 48]>,
    // Guidance only. A reopened display never inherits the old request or grant.
    pub after_handback: bool,
    pub needs_observation: bool,
    desktop_until_ms: i64,
}

#[derive(Debug, Clone)]
pub struct ManagedVdEntry {
    pub(crate) input: InputState,
    pub owner: Option<String>,
    pub display_id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub allow_lockscreen_vd: bool,
    pub foreground_pkg: Option<String>,
    pub app_label: Option<String>,
    pub icon_sha256: Option<String>,
    pub icon_png_b64: Option<String>,
    pub human_yield_until_ms: i64,
    pub human_locked: bool,
    pub app_exited: bool,
    pub app_epoch: u64,
    pub last_used_ms: i64,
    pub worker_gen: u64,
    pub created_seq: u64,
}

/// Capture the display and its completed write count before prompting. The
/// snapshot borrows the original entry without holding a lock during approval.
#[derive(Clone, Copy)]
pub(crate) struct DisplayChange<'a> {
    display: &'a ManagedVdEntry,
    writes: u64,
}

impl DisplayChange<'_> {
    fn check(&self, current: &ManagedVdEntry, writes: u64) -> Result<()> {
        current.check_viewer_target(self.display)?;
        anyhow::ensure!(writes == self.writes, "DISPLAY_CHANGED");
        Ok(())
    }
}

impl ManagedVdEntry {
    pub(crate) fn prepare_change(&self) -> Result<DisplayChange<'_>> {
        Ok(DisplayChange {
            display: self,
            writes: *self.input.turn.try_lock().context("INPUT_BUSY")?,
        })
    }

    /// Refresh dimensions in place. Polling a route must never replace the
    /// input mutex or reset the takeover timer of an existing display.
    fn update_layout(&mut self, width: u32, height: u32, dpi: u32) -> bool {
        if (self.width, self.height, self.dpi) == (width, height, dpi) {
            return false;
        }
        self.width = width;
        self.height = height;
        self.dpi = dpi;
        self.invalidate_layout();
        true
    }

    fn advance_app_epoch(&mut self) {
        self.app_epoch = self.app_epoch.wrapping_add(1);
        self.input.tap_scope.send_replace(());
    }

    fn interrupt_remote_input(&mut self) {
        self.input.revision = self.input.revision.wrapping_add(1);
        self.input.tap_scope.send_replace(());
    }

    fn invalidate_layout(&mut self) {
        self.interrupt_remote_input();
        self.input.layout_id = Some(format!(
            "{}-{}-{}x{}-{}-{}",
            self.display_id,
            self.created_seq,
            self.width,
            self.height,
            self.dpi,
            self.input.revision
        ));
    }
}

#[derive(Debug, Clone)]
pub struct MatchedRule {
    pub action: RuleAction,
    pub pseudonymize: bool,
}

/// Captured before a remote write waits for the user or enters the SQLite queue.
/// The short read guard serializes synchronous commit with a concurrent pause.
#[derive(Clone)]
pub struct ActCommit {
    leaf: Option<Arc<phone_mcp_core::config::AllowedClientEntry>>,
    deadline: Arc<SyncMutex<Option<tokio::time::Instant>>>,
    policy: Arc<RwLock<(KillSwitch, CancellationToken)>>,
    permit: CancellationToken,
    connection: CancellationToken,
}

impl ActCommit {
    // Lifecycle operations may have waited on probes and the Android worker
    // since the prompt. Recheck the original pin while holding the display lock.
    fn check_lifecycle(&self, state: &DaemonState) -> Result<()> {
        self.run(|| {
            if let Some(leaf) = &self.leaf {
                anyhow::ensure!(
                    state.identity_scope.as_deref() == Some(leaf.scope()),
                    "AGENT_AUTHORIZATION_CHANGED"
                );
                approval::current(&state.paths, leaf)?;
            }
            Ok(())
        })
    }

    fn limit(&self, until: Option<tokio::time::Instant>) {
        if let Some(t) = until {
            let mut end = self.deadline.lock();
            *end = Some(end.map_or(t, |previous| t.min(previous)));
        }
    }

    #[cfg(test)]
    pub fn for_storage_test() -> Self {
        Self {
            policy: Arc::new(RwLock::new((
                KillSwitch::default(),
                CancellationToken::new(),
            ))),
            permit: CancellationToken::new(),
            connection: CancellationToken::new(),
            leaf: None,
            deadline: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn disconnect_for_test(&self) {
        self.connection.cancel();
    }

    pub async fn policy_changed(&self) {
        self.permit.cancelled().await;
    }

    pub fn run<T>(&self, write: impl FnOnce() -> Result<T>) -> Result<T> {
        let current = self.policy.read();
        if self
            .deadline
            .lock()
            .is_some_and(|t| tokio::time::Instant::now() >= t)
        {
            bail!("APPROVAL_EXPIRED")
        }
        // The SQLite actor can outlive the request future that enqueued this write.
        if self.connection.is_cancelled() {
            bail!("CLIENT_DISCONNECTED: authorization lost before commit");
        }
        if current.0.act_paused || self.permit.is_cancelled() {
            bail!("ACT_PAUSED_BY_USER: policy changed before commit");
        }
        write()
    }
}

#[cfg(test)]
type TestFixture<T> = Arc<SyncMutex<Option<T>>>;
#[cfg(test)]
type TestStreamQueue = VecDeque<(tokio::io::DuplexStream, crate::android::ShellVdStreamInfo)>;

type ActPeer = (u64, Peer<RoleServer>, Option<String>);

#[derive(Clone)]
pub struct DaemonState {
    // Set only from the policy entry matched by the authenticated TLS leaf.
    identity_scope: Option<String>,
    temporary_apps: Option<approval::TemporaryApps>,
    activity: Arc<SyncMutex<HashMap<String, access::Activity>>>,
    approvals: Arc<approval::Queue>,
    pub(crate) launcher: crate::launcher_apps::Launcher,
    pub lan: tokio::sync::watch::Sender<Option<Arc<crate::lan::Listener>>>,
    pub lan_changes: Arc<AsyncMutex<()>>,
    pub wifi: Arc<SyncMutex<crate::lan::wifi::Policy>>,
    vd_lifecycle: Arc<AsyncMutex<()>>,
    pub launch_lock: Arc<AsyncMutex<()>>,
    pub mode: RuntimeMode,
    // Provisioned at boot from the local APK pin. The Bridge connection
    // independently verifies the live package and both credentials.
    pub(crate) shell_manager_uid: Option<u32>,
    pub paths: ModePaths,
    pub config: DaemonConfig,
    retention: Arc<RwLock<retention::Limits>>,
    retention_lock: Arc<AsyncMutex<()>>,
    pub store: EventStore,
    pub android: AndroidBridge,
    pub snapshots: SnapshotCache,
    pub rules: Arc<RwLock<Vec<CaptureRule>>>,
    policy: Arc<RwLock<(KillSwitch, CancellationToken)>>,
    pub bridge: Arc<RwLock<BridgeConnInfo>>,
    capture: Arc<SyncMutex<capture::CaptureLink>>,
    pub vdhost: Arc<RwLock<BridgeConnInfo>>,
    pub vds: Arc<RwLock<HashMap<u32, ManagedVdEntry>>>,
    pub(crate) primary_turn: Arc<AsyncMutex<u64>>,
    vd_tombstones: Arc<RwLock<VecDeque<VdTombstone>>>,
    icon_cache: Arc<RwLock<HashMap<String, CachedAppIcon>>>,
    vd_seq: Arc<AtomicU64>,
    surface_host_registered_gen: Arc<AtomicU64>,
    surface_host_reg_lock: Arc<AsyncMutex<()>>,
    bridge_push_tx: Arc<RwLock<Option<UnboundedSender<IpcMessage>>>>,
    vdhost_push_tx: Arc<RwLock<Option<UnboundedSender<IpcMessage>>>>,
    vdhost_sent_icons: Arc<SyncMutex<HashSet<String>>>,
    act_mcp_peers: Arc<SyncMutex<Vec<ActPeer>>>,
    act_peer_seq: Arc<AtomicU64>,
    vd_events_tx: broadcast::Sender<String>,
    active_vd_streams: Arc<SyncMutex<HashMap<u32, ActiveVdStream>>>,
    stream_seq: Arc<AtomicU64>,
    vd_move_gate_ok_at: Arc<SyncMutex<HashMap<u32, Instant>>>,
    preview_open_seq: Arc<AtomicU64>,
    preview_focus_display_id: Arc<RwLock<Option<u32>>>,
    pub vdhost_wake_notify: Arc<Notify>,
    pub vd_ready_notify: Arc<Notify>,
    pub started_at_ms: i64,
    #[cfg(test)]
    pub test_vd_input_log: TestFixture<Vec<(u32, String)>>,
    #[cfg(test)]
    pub test_destroy_log: TestFixture<Vec<(Option<u32>, bool)>>,
    #[cfg(test)]
    pub test_register_surface_calls: TestFixture<Vec<u64>>,
    #[cfg(test)]
    pub test_window_states: TestFixture<HashMap<u32, gate::DeviceWindowState>>,
    #[cfg(test)]
    pub test_stream_pipes: TestFixture<HashMap<u32, TestStreamQueue>>,
    #[cfg(test)]
    pub test_stream_stop_log: TestFixture<Vec<u32>>,
    #[cfg(test)]
    pub test_relaunch_log: TestFixture<Vec<(u32, String)>>,
}

pub fn sanitize_vd_name(raw: Option<&str>) -> String {
    let trimmed = raw.map(str::trim).unwrap_or("");
    if trimmed.is_empty() {
        return DEFAULT_VD_NAME.to_string();
    }
    let clean: String = trimmed
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let clean = clean.trim();
    if clean.is_empty() {
        DEFAULT_VD_NAME.to_string()
    } else {
        clean.to_string()
    }
}

impl DaemonState {
    pub fn for_identity(&self, identity_scope: Option<String>) -> Self {
        let mut next = self.clone();
        next.identity_scope = identity_scope;
        next.temporary_apps = None;
        next.snapshots.scope(Default::default());
        next
    }

    pub fn identity_scope(&self) -> Option<&str> {
        self.identity_scope.as_deref()
    }

    /// A deployment property, independent of whether the Manager process is
    /// currently running. A disconnect must never downgrade phone approval.
    pub(crate) fn has_manager(&self) -> bool {
        self.mode == RuntimeMode::Root || self.shell_manager_uid.is_some()
    }

    pub fn is_identity_scoped(&self) -> bool {
        self.identity_scope.is_some()
    }

    fn can_see(&self, owner: &Option<String>) -> bool {
        self.identity_scope.is_none() || self.identity_scope == *owner
    }

    pub fn can_access_display(&self, id: u32) -> bool {
        !self.is_identity_scoped() || self.is_active_vd(id)
    }

    // The helper has one global namespace and truncates names at 48 UTF-16 units.
    // Use a fixed-width opaque name so two agents can both ask for "default".
    fn worker_vd_name(&self, name: &str) -> Result<String> {
        if let Some(id) = &self.identity_scope {
            let key = format!("{id}\0{name}");
            let digest = phone_mcp_core::pqc::sha384_hex(key.as_bytes());
            Ok(format!("@vd-{}", &digest[..44]))
        } else if name.starts_with("@vd-") {
            bail!("reserved virtual display name")
        } else {
            Ok(name.to_owned())
        }
    }

    pub fn all_vd_ids_for_conflict_check(&self) -> Vec<u32> {
        self.for_identity(None).active_vd_ids()
    }

    pub fn new(
        mode: RuntimeMode,
        paths: ModePaths,
        config: DaemonConfig,
        master_key: Zeroizing<[u8; 32]>,
        rules: Vec<CaptureRule>,
    ) -> Result<Self> {
        let limits = retention::Limits::load(&paths, &config)?;
        let initial_cutoff = limits.cutoff();

        // Persist pauses only. Lockscreen access must always default to disabled.
        let mut switches = KillSwitch::default();
        match std::fs::read(paths.data_dir.join("pauses.json")) {
            Ok(raw) => {
                let saved: KillSwitch =
                    serde_json::from_slice(&raw).context("invalid pauses.json")?;
                switches.act_paused = saved.act_paused;
                switches.capture_paused = saved.capture_paused;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }

        let store = EventStore::open(paths.db_path.clone(), master_key, initial_cutoff)?;
        let android = AndroidBridge::with_paths(
            mode == RuntimeMode::Root,
            config.vdhost_package.clone(),
            paths.shell_helper_dex_path.clone(),
        );

        // Strip any rule that violates immutable Layer 1 or self-package capture deny-list on load
        let clean_rules: Vec<CaptureRule> = rules
            .into_iter()
            .filter(|r| !safety::is_capture_denied_package(&r.package))
            .collect();

        let (vd_events_tx, _) = broadcast::channel(VD_EVENTS_BROADCAST_CAP);

        Ok(Self {
            identity_scope: None,
            temporary_apps: None,
            activity: Default::default(),
            approvals: Default::default(),
            launcher: Default::default(),
            lan: tokio::sync::watch::channel(None).0,
            lan_changes: Arc::new(AsyncMutex::new(())),
            wifi: Default::default(),
            vd_lifecycle: Arc::new(AsyncMutex::new(())),
            launch_lock: Arc::new(AsyncMutex::new(())),
            shell_manager_uid: None,
            mode,
            paths,
            config,
            retention: Arc::new(RwLock::new(limits)),
            retention_lock: Default::default(),
            store,
            android,
            snapshots: SnapshotCache::default(),
            rules: Arc::new(RwLock::new(clean_rules)),
            policy: Arc::new(RwLock::new((switches, CancellationToken::new()))),
            bridge: Arc::new(RwLock::new(BridgeConnInfo::default())),
            capture: Arc::default(),
            vdhost: Arc::new(RwLock::new(BridgeConnInfo::default())),
            vds: Arc::new(RwLock::new(HashMap::new())),
            primary_turn: Arc::default(),
            vd_tombstones: Arc::new(RwLock::new(VecDeque::with_capacity(MAX_VD_TOMBSTONES))),
            icon_cache: Arc::new(RwLock::new(HashMap::new())),
            vd_seq: Arc::new(AtomicU64::new(1)),
            surface_host_registered_gen: Arc::new(AtomicU64::new(0)),
            surface_host_reg_lock: Arc::new(AsyncMutex::new(())),
            bridge_push_tx: Arc::new(RwLock::new(None)),
            vdhost_push_tx: Arc::new(RwLock::new(None)),
            vdhost_sent_icons: Arc::new(SyncMutex::new(HashSet::new())),
            act_mcp_peers: Arc::new(SyncMutex::new(Vec::new())),
            act_peer_seq: Arc::new(AtomicU64::new(1)),
            vd_events_tx,
            active_vd_streams: Arc::new(SyncMutex::new(HashMap::new())),
            stream_seq: Arc::new(AtomicU64::new(1)),
            vd_move_gate_ok_at: Arc::new(SyncMutex::new(HashMap::new())),
            preview_open_seq: Arc::new(AtomicU64::new(0)),
            preview_focus_display_id: Arc::new(RwLock::new(None)),
            vdhost_wake_notify: Arc::new(Notify::new()),
            vd_ready_notify: Arc::new(Notify::new()),
            started_at_ms: now_epoch_ms(),
            #[cfg(test)]
            test_vd_input_log: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_destroy_log: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_register_surface_calls: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_window_states: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_stream_pipes: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_stream_stop_log: Arc::new(SyncMutex::new(None)),
            #[cfg(test)]
            test_relaunch_log: Arc::new(SyncMutex::new(None)),
        })
    }

    pub fn kill_switch(&self) -> KillSwitch {
        self.policy.read().0
    }

    pub fn act_commit(&self, connection: CancellationToken) -> Result<ActCommit> {
        Ok(ActCommit {
            policy: self.policy.clone(),
            permit: self.act_permit()?,
            leaf: None,
            deadline: Default::default(),
            connection,
        })
    }

    pub fn act_permit(&self) -> Result<CancellationToken> {
        let policy = self.policy.read();
        if policy.0.act_paused {
            bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
        }
        Ok(policy.1.clone())
    }

    #[cfg(test)]
    pub fn set_kill_switch(&self, ks: KillSwitch) {
        self.update_kill_switch(|_| ks).unwrap();
    }

    pub fn update_kill_switch(
        &self,
        update: impl FnOnce(KillSwitch) -> KillSwitch,
    ) -> Result<(KillSwitch, KillSwitch)> {
        let mut policy = self.policy.write();
        let prev = policy.0;
        let mut next = update(prev);
        let disk = write_secret_file(
            &self.paths.data_dir.join("pauses.json"),
            &serde_json::to_vec(&serde_json::json!({
                "act_paused": next.act_paused,
                "capture_paused": next.capture_paused,
            }))?,
        );
        if disk.is_err() {
            // A failed write may tighten policy in RAM, never relax it.
            next.act_paused |= prev.act_paused;
            next.capture_paused |= prev.capture_paused;
            next.allow_lockscreen_vd = prev.allow_lockscreen_vd;
            next.vd_bubble_enabled = prev.vd_bubble_enabled;
        }
        policy.0 = next;
        let invalidate = next.act_paused || next.allow_lockscreen_vd != prev.allow_lockscreen_vd;
        if invalidate {
            policy.1.cancel();
            policy.1 = CancellationToken::new();
        }
        drop(policy);
        self.clear_vd_gate_cache(None);
        if next.act_paused {
            let mut ended_help = false;
            for tomb in self.vd_tombstones.write().iter_mut() {
                ended_help |= tomb.phone_help().is_some();
                tomb.handoff = None;
            }
            if ended_help {
                self.vd_ready_notify.notify_waiters();
                self.approvals_changed();
            }
        }
        if invalidate {
            self.cancel_all_vd_streams(StreamStopReason::SensitiveOrPaused);
        }
        disk.context("could not persist pauses")?;
        Ok((prev, next))
    }

    /// Subscribe to real-time `GET /internal/vd/events` SSE JSON snapshots.
    pub fn subscribe_vd_events(&self) -> broadcast::Receiver<String> {
        self.vd_events_tx.subscribe()
    }

    async fn probe_display0_screen_and_lock(&self) -> (bool, bool) {
        #[cfg(test)]
        if let Some(d0) = self
            .test_window_states
            .lock()
            .as_ref()
            .and_then(|m| m.get(&0).cloned())
        {
            return (d0.screen_on, d0.locked);
        }
        gate::probe_screen_and_lock_state().await
    }

    fn format_vd_events_json(
        &self,
        entries: &[ManagedVdEntry],
        fg_map: &HashMap<u32, String>,
        screen_on: bool,
        locked: bool,
    ) -> String {
        let ks = self.kill_switch();
        let (preview_open_seq, preview_focus_display_id) = self.preview_open_state();
        let active_displays: Vec<VirtualDisplayInfo> = entries
            .iter()
            .map(|e| self.entry_to_vd_info(e, fg_map.get(&e.display_id).cloned()))
            .collect();
        let handoff = if active_displays.is_empty() && !ks.act_paused {
            self.last_phone_handoff().map(|(key, _)| key)
        } else {
            None
        };
        let policy = self.identity_policy().ok();
        let viewer = policy
            .as_ref()
            .map(|p| p.viewer_access())
            .unwrap_or(phone_mcp_core::config::DisplayAccess::Off);
        let can_destroy = viewer == phone_mcp_core::config::DisplayAccess::Control
            && policy
                .as_ref()
                .is_some_and(|p| p.permissions.as_ref().is_none_or(|r| r.viewer_destroy));
        serde_json::json!({
            "viewer_access":viewer,
            "viewer_destroy":can_destroy,
            "active_displays": active_displays,
            "phone_handoff": handoff,
            "act_paused": ks.act_paused,
            "allow_lockscreen_vd": ks.allow_lockscreen_vd,
            "screen_on": screen_on,
            "locked": locked,
            "preview_open_seq": preview_open_seq,
            "preview_focus_display_id": preview_focus_display_id,
        })
        .to_string()
    }

    /// Return current `(preview_open_seq, preview_focus_display_id)` for desktop preview reopen/focus.
    pub fn preview_open_state(&self) -> (u64, Option<u32>) {
        let seq = self.preview_open_seq.load(Ordering::Acquire);
        let focus = *self.preview_focus_display_id.read();
        if self.is_identity_scoped() && !focus.is_some_and(|id| self.is_active_vd(id)) {
            return (0, None);
        }
        (seq, focus)
    }

    /// Record a phone-initiated request (from Prism or Bubble) to open/focus desktop `phone-mcp-view`.
    /// Rejects when `act_paused=true`, when no VD is active, or if an explicit `display_id` is inactive.
    pub fn request_desktop_preview(&self, display_id: Option<u32>) -> Result<(u64, Option<u32>)> {
        if self.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
        }
        let active = self.active_vds();
        if active.is_empty() {
            bail!("NO_ACTIVE_VIRTUAL_DISPLAY: no active VirtualDisplay to preview on desktop");
        }
        let focus_id = match display_id {
            Some(0) => bail!("INVALID_DISPLAY_ID: cannot preview primary display 0"),
            Some(did) => {
                if !active.iter().any(|v| v.display_id == did) {
                    bail!("{}", self.format_inactive_vd_error(did));
                }
                Some(did)
            }
            None => active.first().map(|v| v.display_id),
        };
        *self.preview_focus_display_id.write() = focus_id;
        let seq = self.preview_open_seq.fetch_add(1, Ordering::AcqRel) + 1;
        Ok((seq, focus_id))
    }

    /// Build a live `/internal/vd/events` JSON payload (used on initial SSE connect & lag catch-up).
    pub async fn current_vd_events_json(&self) -> String {
        let ((entries, fg_map), (screen_on, locked)) = tokio::join!(
            self.collect_vd_state_snapshot(),
            self.probe_display0_screen_and_lock(),
        );
        self.format_vd_events_json(&entries, &fg_map, screen_on, locked)
    }

    /// Claim the single active `PMV1` stream slot for `display_id`, cancelling any previous viewer cleanly.
    pub fn register_vd_stream(
        &self,
        display_id: u32,
    ) -> (
        u64,
        CancellationToken,
        Arc<SyncMutex<Option<StreamStopReason>>>,
    ) {
        let stream_id = self.stream_seq.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let stop_reason = Arc::new(SyncMutex::new(None));
        let prev = {
            let mut guard = self.active_vd_streams.lock();
            guard.insert(
                display_id,
                ActiveVdStream {
                    viewer: None,
                    stream_id,
                    cancel: cancel.clone(),
                    stop_reason: stop_reason.clone(),
                },
            )
        };
        if let Some(old) = prev {
            *old.stop_reason.lock() = Some(StreamStopReason::Replaced);
            old.cancel.cancel();
        }
        (stream_id, cancel, stop_reason)
    }

    /// Cancel the active `PMV1` stream on `display_id` (if any) with explicit `reason`.
    pub fn cancel_vd_stream(&self, display_id: u32, reason: StreamStopReason) {
        let active = self
            .active_vd_streams
            .lock()
            .get(&display_id)
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()));
        if let Some((cancel, slot)) = active {
            let mut guard = slot.lock();
            if guard.is_none() {
                *guard = Some(reason);
            }
            drop(guard);
            cancel.cancel();
        }
    }

    /// Cancel the active `PMV1` stream on `display_id` ONLY if `stream_id` is still the current owner
    /// (prevents a retiring watcher task from cancelling a newer replacement stream).
    pub fn cancel_vd_stream_if_current(
        &self,
        display_id: u32,
        stream_id: u64,
        reason: StreamStopReason,
    ) {
        let active = self
            .active_vd_streams
            .lock()
            .get(&display_id)
            .filter(|s| s.stream_id == stream_id)
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()));
        if let Some((cancel, slot)) = active {
            let mut guard = slot.lock();
            if guard.is_none() {
                *guard = Some(reason);
            }
            drop(guard);
            cancel.cancel();
        }
    }

    /// Cancel ALL active `PMV1` streams cleanly (e.g. on `act_paused=true`, `destroy_all_vds`, or shutdown).
    pub fn cancel_all_vd_streams(&self, reason: StreamStopReason) {
        let active: Vec<(CancellationToken, Arc<SyncMutex<Option<StreamStopReason>>>)> = self
            .active_vd_streams
            .lock()
            .values()
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()))
            .collect();
        for (cancel, slot) in active {
            let mut guard = slot.lock();
            if guard.is_none() {
                *guard = Some(reason);
            }
            drop(guard);
            cancel.cancel();
        }
    }

    /// Release the stream slot for `display_id` ONLY if `stream_id` is still the current owner.
    /// Returns `true` when this caller still owns the encoder and must call `vd_stream_stop`.
    pub fn clear_vd_stream_if_current(&self, display_id: u32, stream_id: u64) -> bool {
        let mut guard = self.active_vd_streams.lock();
        if guard
            .get(&display_id)
            .is_some_and(|s| s.stream_id == stream_id)
        {
            guard.remove(&display_id);
            true
        } else {
            false
        }
    }

    pub fn is_recent_vd_gate_ok(&self, display_id: u32) -> bool {
        #[cfg(test)]
        if self.test_window_states.lock().is_some() {
            return false;
        }
        let guard = self.vd_move_gate_ok_at.lock();
        guard
            .get(&display_id)
            .is_some_and(|&ts| ts.elapsed() <= Duration::from_millis(VD_GATE_CACHE_TTL_MS as u64))
    }

    pub fn publish_gate_check(
        &self,
        before: &ManagedVdEntry,
        stream: Option<u64>,
        permit: &CancellationToken,
    ) -> Result<()> {
        let vds = self.vds.read();
        let streams = self.active_vd_streams.lock();
        if permit.is_cancelled()
            || self.android.worker_generation() != before.worker_gen
            || !vds.get(&before.display_id).is_some_and(|vd| {
                vd.created_seq == before.created_seq
                    && vd.worker_gen == before.worker_gen
                    && vd.app_epoch == before.app_epoch
                    && vd.foreground_pkg == before.foreground_pkg
                    && vd.input.layout_id == before.input.layout_id
            })
            || stream.is_some_and(|id| {
                !streams
                    .get(&before.display_id)
                    .is_some_and(|s| s.stream_id == id && !s.cancel.is_cancelled())
            })
        {
            bail!("BLOCKED_SENSITIVE_CONTEXT: stale virtual display gate check");
        }
        // A view-only stream cannot prime the remote input cache.
        if before.input.help.is_none() {
            self.record_vd_gate_ok(before.display_id);
        }
        Ok(())
    }

    pub fn record_vd_gate_ok(&self, display_id: u32) {
        self.vd_move_gate_ok_at
            .lock()
            .insert(display_id, Instant::now());
    }

    pub fn clear_vd_gate_cache(&self, display_id: Option<u32>) {
        let mut guard = self.vd_move_gate_ok_at.lock();
        match display_id {
            Some(id) => {
                guard.remove(&id);
            }
            None => guard.clear(),
        }
    }

    pub fn set_peer_connected(&self, role: PeerRole, info: BridgeConnInfo) {
        match role {
            PeerRole::Bridge => {
                *self.bridge.write() = info;
            }
            PeerRole::Capture => {
                let mut link = self.capture.lock();
                let changed = link.connected != info.connected;
                *link = capture::CaptureLink::default();
                link.connected = info.connected;
                drop(link);
                if changed {
                    self.capture_changed();
                }
            }
            PeerRole::VdHost => {
                // Reset surface-host registration generation on every VdHost connect/disconnect
                // so a newly connected VdHost session always receives the live IVdSurface IBinder.
                self.surface_host_registered_gen.store(0, Ordering::Release);
                *self.vdhost.write() = info;
            }
        }
    }

    pub fn bridge_info(&self) -> BridgeConnInfo {
        self.bridge.read().clone()
    }

    pub fn vdhost_info(&self) -> BridgeConnInfo {
        self.vdhost.read().clone()
    }

    pub fn set_peer_push_tx(&self, role: PeerRole, tx: Option<UnboundedSender<IpcMessage>>) {
        match role {
            PeerRole::Bridge => {
                *self.bridge_push_tx.write() = tx;
            }
            PeerRole::Capture => self.capture.lock().tx = tx,
            PeerRole::VdHost => {
                // Reset per-connection icon dedup table whenever VdHost connects or disconnects
                // so a fresh VdHost connection immediately receives all active VD icons.
                let mut sent = self.vdhost_sent_icons.lock();
                sent.clear();
                *self.vdhost_push_tx.write() = tx;
            }
        }
    }

    /// Return all live managed VirtualDisplays in deterministic creation order,
    /// automatically pruning any stale entries from a restarted `ShellHelper` worker.
    pub fn active_vds(&self) -> Vec<ManagedVdEntry> {
        let cur_gen = self.android.worker_generation();
        let mut stale_ids = Vec::new();
        let mut entries: Vec<ManagedVdEntry> = {
            let guard = self.vds.read();
            let mut list = Vec::with_capacity(guard.len());
            for entry in guard.values() {
                if entry.worker_gen != cur_gen {
                    stale_ids.push(entry.display_id);
                } else if self.can_see(&entry.owner) {
                    list.push(entry.clone());
                }
            }
            list
        };
        if !stale_ids.is_empty() {
            let mut guard = self.vds.write();
            let mut close_help = false;
            for id in stale_ids {
                if let Some(entry) = guard.get(&id)
                    && entry.worker_gen != self.android.worker_generation()
                {
                    close_help |= entry.input.help.is_some();
                    guard.remove(&id);
                    self.snapshots.clear_display(id);
                }
            }
            drop(guard);
            if close_help {
                self.vd_ready_notify.notify_waiters();
                self.approvals_changed();
            }
        }
        entries.sort_by_key(|e| e.created_seq);
        entries
    }

    pub fn active_vd(&self, display_id: u32) -> Option<ManagedVdEntry> {
        self.active_vds()
            .into_iter()
            .find(|e| e.display_id == display_id)
    }

    pub fn is_active_vd(&self, display_id: u32) -> bool {
        display_id > 0 && self.active_vd(display_id).is_some()
    }

    pub fn active_vd_ids(&self) -> Vec<u32> {
        self.active_vds()
            .into_iter()
            .map(|e| e.display_id)
            .collect()
    }

    #[allow(dead_code)]
    pub fn first_active_vd(&self) -> Option<ManagedVdEntry> {
        self.active_vds().into_iter().next()
    }

    /// Insert or update a VirtualDisplay pool entry directly (enforces `MAX_VIRTUAL_DISPLAYS` for new names).
    pub fn insert_vd_entry(&self, mut entry: ManagedVdEntry) -> Result<()> {
        if entry.created_seq == 0 {
            entry.created_seq = self.vd_seq.fetch_add(1, Ordering::Relaxed);
        }
        let mut guard = self.vds.write();
        if !self.can_see(&entry.owner)
            || guard
                .get(&entry.display_id)
                .is_some_and(|vd| vd.owner != entry.owner)
        {
            bail!("INVALID_DISPLAY_ID");
        }
        let existing_same_name: Option<u32> = guard
            .values()
            .find(|v| v.name == entry.name && v.owner == entry.owner)
            .map(|v| v.display_id);
        if existing_same_name.is_none()
            && !guard.contains_key(&entry.display_id)
            && guard.len() >= MAX_VIRTUAL_DISPLAYS
        {
            bail!(
                "MAX_VIRTUAL_DISPLAYS_REACHED (max {MAX_VIRTUAL_DISPLAYS}): destroy an existing virtual display before creating '{}'",
                entry.name
            );
        }
        let new_id = entry.display_id;
        let mut tombs = self.vd_tombstones.write();
        if tombs
            .iter()
            .any(|t| t.display_id == new_id && t.phone_help().is_some())
        {
            bail!("DISPLAY_CHANGED");
        }
        if let Some(old_id) = existing_same_name
            && old_id != entry.display_id
        {
            guard.remove(&old_id);
            self.snapshots.clear_display(old_id);
        }
        guard.insert(new_id, entry);
        // Clear any stale tombstone if Android reuses this display_id for a newly created VD.
        tombs.retain(|t| t.display_id != new_id);
        for tomb in tombs
            .iter_mut()
            .filter(|t| t.owner == self.identity_scope && t.phone_help().is_none())
        {
            tomb.handoff = None;
        }
        Ok(())
    }

    fn record_vd_tombstone(&self, entry: &ManagedVdEntry, reason: VdCloseReason) {
        let mut tombs = self.vd_tombstones.write();
        tombs.retain(|t| t.display_id != entry.display_id);
        while tombs.len() >= MAX_VD_TOMBSTONES {
            // Owner-held requests are reserved separately from ordinary history.
            let Some(index) = tombs.iter().position(|t| t.phone_help().is_none()) else {
                return;
            };
            tombs.remove(index);
        }
        tombs.push_back(VdTombstone {
            owner: entry.owner.clone(),
            display_id: entry.display_id,
            name: entry.name.clone(),
            foreground_pkg: entry.foreground_pkg.clone(),
            reason,
            closed_at_ms: now_epoch_ms(),
            handoff: (reason == VdCloseReason::HandedOffToUser
                && entry.movable_help()
                && !entry.app_exited
                && !entry.human_locked
                && entry.foreground_pkg.as_deref().is_some_and(|pkg| {
                    crate::actuation::validate_launch_target(false, pkg, None).is_ok()
                }))
            .then(|| ManagedVdEntry {
                icon_png_b64: None,
                icon_sha256: None,
                // Reopening creates a new display. Never carry a previous
                // handback or permission to act on the retired frame across.
                input: InputState {
                    help: entry.input.help.clone(),
                    needs_observation: true,
                    ..Default::default()
                },
                ..entry.clone()
            }),
        });
    }

    // The last closure belonging to this exact identity explains an empty
    // preview. A handoff exposes neither the main screen nor its current app.
    fn last_phone_handoff(&self) -> Option<(VdHandoff, ManagedVdEntry)> {
        let tombs = self.vd_tombstones.read();
        let tomb = tombs
            .iter()
            .rev()
            .find(|t| t.owner == self.identity_scope)?;
        if tomb.phone_help().is_some() {
            return None;
        }
        Some((
            VdHandoff {
                display_id: tomb.display_id,
                closed_at_ms: tomb.closed_at_ms,
            },
            tomb.handoff.clone()?,
        ))
    }

    pub fn handoff_package(&self, key: VdHandoff) -> Result<String> {
        self.last_phone_handoff()
            .filter(|(k, _)| *k == key && self.active_vds().is_empty())
            .and_then(|(_, entry)| entry.foreground_pkg)
            .context("HANDOFF_EXPIRED")
    }

    pub fn has_handoff(&self, key: VdHandoff) -> bool {
        self.last_phone_handoff()
            .is_some_and(|(current, _)| current == key)
            && self.active_vds().is_empty()
    }

    /// An explicit, signed request from the original owner. The retired ID
    /// is only a reference. Never send input to it or to the phone display.
    #[cfg(test)]
    pub async fn reopen_handoff(&self, key: VdHandoff) -> Result<(u32, String)> {
        self.reopen_authorized(key, None).await
    }

    pub async fn reopen_authorized(
        &self,
        key: VdHandoff,
        commit: Option<&ActCommit>,
    ) -> Result<(u32, String)> {
        let permit = self.act_permit()?;
        let _launch = self.launch_lock.lock().await;
        let _lifecycle = self.vd_lifecycle.lock().await;
        let (_, entry) = self
            .last_phone_handoff()
            .filter(|(current, _)| *current == key && self.active_vds().is_empty())
            .ok_or_else(|| anyhow!("HANDOFF_EXPIRED"))?;
        if self.all_vd_ids_for_conflict_check().len() >= MAX_VIRTUAL_DISPLAYS {
            bail!("MAX_VIRTUAL_DISPLAYS_REACHED");
        }
        let main = gate::check_display_context(0, None, false).await?;
        let package = entry.foreground_pkg.as_deref().context("HANDOFF_EXPIRED")?;
        gate::check_main_display_foreground_conflict(&main, package)?;
        let id = self.restore_display(&entry, &permit, commit).await?;
        self.prepare_vd_host(true).await;
        let _ = self.write_health_file().await;
        self.notify_vd_state_changed().await;
        // Keep the intended app from the validated handoff. The caller
        // probes readiness after releasing the launch and lifecycle locks.
        Ok((id, package.to_owned()))
    }

    /// Look up the most recent tombstone recorded for `display_id` (bounded to last 10 destroyed VDs).
    pub fn recent_vd_tombstone(&self, display_id: u32) -> Option<VdTombstone> {
        let tombs = self.vd_tombstones.read();
        tombs
            .iter()
            .rev()
            .find(|t| t.display_id == display_id && self.can_see(&t.owner))
            .cloned()
    }

    /// Format an actionable error message when a caller references a non-active `display_id > 0`,
    /// surfacing exact teardown causality from the recent-VD tombstone ring buffer when available.
    pub fn format_inactive_vd_error(&self, display_id: u32) -> String {
        let active_ids = self.active_vd_ids();
        if let Some(t) = self.recent_vd_tombstone(display_id) {
            match t.reason {
                VdCloseReason::IdleExpired => format!(
                    "VD_IDLE_EXPIRED: display_id {display_id} ('{}') expired after {}s inactivity (create a new VD if still needed)",
                    t.name, VD_IDLE_TIMEOUT_SECS
                ),
                VdCloseReason::HandedOffToUser => format!(
                    "VD_HANDED_OFF_TO_USER: display_id {display_id} ('{}', pkg='{}') was closed because the user opened the app on main display 0 — stop background control",
                    t.name,
                    t.foreground_pkg.as_deref().unwrap_or("unknown")
                ),
                VdCloseReason::DismissedByUser => format!(
                    "VD_DISMISSED_BY_USER: display_id {display_id} ('{}') was explicitly dismissed by the user (Bubble dismissed / Disable_Bubble) — do NOT silently reopen without asking",
                    t.name
                ),
                VdCloseReason::ClosedByPause => format!(
                    "VD_CLOSED_BY_PAUSE: display_id {display_id} ('{}') was closed due to pause/kill-switch",
                    t.name
                ),
                VdCloseReason::LockscreenPolicyChanged => format!(
                    "VD_POLICY_CHANGED: display_id {display_id} ('{}') was retired after a lockscreen setting change. List displays again and refresh screen snapshots.",
                    t.name
                ),
                VdCloseReason::ExplicitDestroy => format!(
                    "INVALID_DISPLAY_ID: display_id {display_id} ('{}') was previously destroyed (active={active_ids:?})",
                    t.name
                ),
            }
        } else {
            format!(
                "INVALID_DISPLAY_ID: display_id {display_id} is not an active managed VirtualDisplay (active={active_ids:?})"
            )
        }
    }

    /// Effective lockscreen allowance for `display_id`: requires BOTH live KillSwitch opt-in
    /// AND that the target VirtualDisplay instance itself was created with `allow_lockscreen=true`.
    pub fn effective_vd_allow_lockscreen(&self, display_id: u32) -> bool {
        if display_id == 0 {
            return false;
        }
        self.kill_switch().allow_lockscreen_vd
            && self
                .active_vd(display_id)
                .is_some_and(|vd| vd.allow_lockscreen_vd)
    }

    pub fn touch_vd(&self, display_id: u32) {
        let mut guard = self.vds.write();
        if let Some(vd) = guard.get_mut(&display_id) {
            vd.last_used_ms = now_epoch_ms();
        }
    }

    // Interrupt the old intent before waiting for its turn. The gesture
    // owner alone sends CANCEL. Its guard stays held until Android replies,
    // so a delayed CANCEL cannot terminate the next human touch.
    async fn interrupt_input(
        &self,
        expected: &ManagedVdEntry,
    ) -> Result<(tokio::sync::OwnedMutexGuard<u64>, u64)> {
        let turn = expected.input.turn.clone();
        if let Ok(guard) = turn.clone().try_lock_owned() {
            return Ok((guard, expected.input.revision));
        }
        let revision = {
            let mut displays = self.vds.write();
            let current = displays
                .get_mut(&expected.display_id)
                .context("INVALID_DISPLAY_ID")?;
            if !Arc::ptr_eq(&current.input.turn, &turn)
                || current.app_epoch != expected.app_epoch
                || current.input.layout_id != expected.input.layout_id
                || !self.can_see(&current.owner)
            {
                bail!("DISPLAY_CHANGED");
            }
            if self.is_identity_scoped() {
                current.check_viewer_target(expected)?;
            }
            current.interrupt_remote_input();
            current.input.revision
        };
        Ok((turn.lock_owned().await, revision))
    }

    /// Serialize with the Android dispatch itself, never with a remote approval.
    /// A stale request must not be delivered to a replacement display.
    pub(crate) async fn human_turn(
        &self,
        expected: &ManagedVdEntry,
    ) -> Result<tokio::sync::OwnedMutexGuard<u64>> {
        // Interrupting a gesture advances the revision once. Any further
        // change while waiting for the turn retires a remote approval.
        let (guard, revision) = self.interrupt_input(expected).await?;
        let current = self
            .active_vd(expected.display_id)
            .context("INVALID_DISPLAY_ID")?;
        if !Arc::ptr_eq(&expected.input.turn, &current.input.turn)
            || expected.app_epoch != current.app_epoch
            || expected.input.layout_id != current.input.layout_id
            || self.is_identity_scoped()
                && (current.human_locked
                    || current.input.revision != revision
                    || current.app_exited != expected.app_exited
                    || current.foreground_pkg != expected.foreground_pkg
                    || current.input.help.is_some())
        {
            bail!("DISPLAY_CHANGED");
        }
        Ok(guard)
    }

    /// Record human touch/key/paste interaction on `display_id`:
    /// - Extends 5s `HUMAN_ACTIVE_YIELD` window (`now + 5_000ms`),
    /// - Refreshes `last_used_ms` so idle reaper doesn't destroy an actively used VD,
    /// - Immediately clears `SnapshotCache` for THIS `display_id` ONLY so AI never acts on stale coords.
    ///
    /// Returns `Ok(true)` ONLY on initial transition into the yield window (caller skips redundant
    /// `VdStateEvent` spam during `ACTION_MOVE` drags).
    pub fn record_human_input(&self, display_id: u32) -> Result<bool> {
        self.record_input(display_id, false)
    }

    pub fn record_desktop_input(&self, display_id: u32) -> Result<bool> {
        self.record_input(display_id, true)
    }

    fn record_input(&self, display_id: u32, desktop: bool) -> Result<bool> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: human VD input requires display_id > 0");
        }
        let cur_gen = self.android.worker_generation();
        let newly_yielding = {
            let mut guard = self.vds.write();
            let Some(vd) = guard.get_mut(&display_id) else {
                bail!(
                    "INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay"
                );
            };
            if vd.worker_gen != cur_gen || !self.can_see(&vd.owner) {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
            }
            let now = now_epoch_ms();
            let was_yielding = now < vd.human_yield_until_ms;
            vd.human_yield_until_ms = now.saturating_add(HUMAN_YIELD_DURATION_MS);
            vd.interrupt_remote_input();
            if desktop {
                vd.input.desktop_until_ms = vd.human_yield_until_ms;
            }
            vd.last_used_ms = now;
            !was_yielding
        };
        self.snapshots.clear_display(display_id);
        Ok(newly_yielding)
    }

    /// Immediately clear the 5s human-priority yield window for `display_id`
    /// (invoked when the user collapses the Bubble or switches to PiP).
    pub fn release_human_yield(&self, display_id: u32) -> Result<bool> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: vd_human_release requires display_id > 0");
        }
        let cur_gen = self.android.worker_generation();
        let mut guard = self.vds.write();
        let Some(vd) = guard.get_mut(&display_id) else {
            bail!("INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay");
        };
        if vd.worker_gen != cur_gen || !self.can_see(&vd.owner) {
            bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
        }
        let now = now_epoch_ms();
        let was_yielding = now < vd.human_yield_until_ms;
        // A phone surface can detach while the desktop is still in use.
        vd.human_yield_until_ms = vd.input.desktop_until_ms;
        Ok(was_yielding && now >= vd.human_yield_until_ms)
    }

    /// Toggle per-VD manual takeover lock (`human_locked`) on `display_id` ONLY,
    /// invalidating stale snapshots on that VD.
    pub fn set_vd_human_lock(&self, display_id: u32, locked: bool) -> Result<bool> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: set_vd_human_lock requires display_id > 0");
        }
        let cur_gen = self.android.worker_generation();
        let changed = {
            let mut guard = self.vds.write();
            let Some(vd) = guard.get_mut(&display_id) else {
                bail!(
                    "INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay"
                );
            };
            if vd.worker_gen != cur_gen || !self.can_see(&vd.owner) {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
            }
            let changed = vd.human_locked != locked;
            if changed {
                vd.interrupt_remote_input();
            }
            vd.human_locked = locked;
            vd.last_used_ms = now_epoch_ms();
            changed
        };
        self.snapshots.clear_display(display_id);
        Ok(changed)
    }

    /// Enforce per-VD human-priority control before ANY `/mcp/act` mutating operation on `display_id > 0`.
    /// - Locked VD -> `VD_HUMAN_LOCKED`
    /// - Active 5s yield window -> `HUMAN_ACTIVE_YIELD` with `retry_after_ms` and `get_screen_tree` refresh guidance.
    pub fn check_vd_human_control(&self, display_id: u32) -> Result<()> {
        self.input_view(display_id, |_| ()).map(drop)
    }

    /// Read the target metadata and human control under the same lock. A
    /// gesture checks this for each sample, without copying icons or peers.
    pub(crate) fn input_view<T>(
        &self,
        display_id: u32,
        project: impl FnOnce(&ManagedVdEntry) -> T,
    ) -> Result<Option<T>> {
        let entries = self.vds.read();
        let Some(vd) = entries.get(&display_id) else {
            return Ok(None);
        };
        if vd.worker_gen != self.android.worker_generation() || !self.can_see(&vd.owner) {
            return Ok(None);
        }
        if vd.input.help.is_some() {
            bail!("OWNER_ASSISTANCE: use handoff status and wait for the phone owner");
        }
        if vd.human_locked {
            bail!(
                "VD_HUMAN_LOCKED: virtual display {display_id} ('{}') is locked by the user for manual takeover; wait until unlocked in the bubble toolbar",
                vd.name
            );
        }
        let now = now_epoch_ms();
        if now < vd.human_yield_until_ms {
            let retry_after_ms = (vd.human_yield_until_ms - now) as u64;
            bail!(
                "HUMAN_ACTIVE_YIELD: user is actively controlling virtual display {display_id} ('{}'); retry_after_ms={retry_after_ms}. Wait {retry_after_ms}ms and call get_screen_tree(display_id={display_id}) before retrying.",
                vd.name
            );
        }
        Ok(Some(project(vd)))
    }

    /// Wake the `PeerRole::VdHost` IPC supervisor out of its reconnect backoff immediately.
    pub fn wake_vdhost_supervisor(&self) {
        self.vdhost_wake_notify.notify_one();
    }

    /// Register an initialized `/mcp/act` MCP peer to receive real-time `phone_mcp.vd_state`
    /// SSE notifications (`notifications/message` consumed silently by `phone-mcp-proxy`).
    pub fn register_act_mcp_peer(&self, peer: Peer<RoleServer>) -> u64 {
        let peer_id = self.act_peer_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self.act_mcp_peers.lock();
        guard.retain(|(_, p, _)| !p.is_transport_closed());
        while guard.len() >= MAX_ACT_MCP_PEERS {
            guard.remove(0);
        }
        guard.push((peer_id, peer, self.identity_scope.clone()));
        peer_id
    }

    /// Check in-memory tracked VirtualDisplays for a single-instance app conflict before creating/launching.
    pub fn check_tracked_vd_app_conflict(
        &self,
        target_pkg: &str,
        exclude_display_id: Option<u32>,
    ) -> Result<()> {
        let pkg = target_pkg.trim();
        if pkg.is_empty() {
            return Ok(());
        }
        for vd in self.for_identity(None).active_vds() {
            if Some(vd.display_id) == exclude_display_id {
                continue;
            }
            if vd.foreground_pkg.as_deref() == Some(pkg) {
                if !self.can_see(&vd.owner) {
                    bail!("VD_APP_CONFLICT: package is already in use");
                }
                bail!(
                    "VD_APP_CONFLICT: package '{pkg}' is already active on virtual display {} ('{}')",
                    vd.display_id,
                    vd.name
                );
            }
        }
        // Read live entries first. A handoff publishes the retired entry
        // before dropping the live display lock.
        if self.phone_holds_app(pkg) {
            bail!("VD_APP_CONFLICT: package is already in use");
        }
        Ok(())
    }

    /// Event-driven wait for `ShellHelperEvent::VdAppReady` matching `(display_id, expected_pkg)`.
    /// Registers the `Notify` waiter BEFORE inspecting state so an already-arrived or racing
    /// `VdAppReady` can never be missed. Returns `false` cleanly on timeout or if the VD closes.
    pub async fn wait_for_vd_app_ready(
        &self,
        display_id: u32,
        expected_pkg: &str,
        timeout: Duration,
    ) -> bool {
        let pkg = expected_pkg.trim();
        if display_id == 0 || pkg.is_empty() {
            return false;
        }
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.vd_ready_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            match self.active_vd(display_id) {
                Some(vd) if !vd.app_exited && vd.foreground_pkg.as_deref() == Some(pkg) => {
                    return true;
                }
                Some(_) => {}
                None => return false,
            }

            if tokio::time::timeout_at(deadline, notified).await.is_err() {
                return false;
            }
        }
    }

    #[allow(deprecated)]
    fn build_vd_state_logging_param(
        active_displays: &[VirtualDisplayInfo],
        act_paused: bool,
        preview_open_seq: u64,
        preview_focus_display_id: Option<u32>,
    ) -> LoggingMessageNotificationParam {
        LoggingMessageNotificationParam::new(
            LoggingLevel::Info,
            serde_json::json!({
                "active_displays": active_displays,
                "act_paused": act_paused,
                "preview_open_seq": preview_open_seq,
                "preview_focus_display_id": preview_focus_display_id,
            }),
        )
        .with_logger(MCP_VD_STATE_LOGGER)
    }

    /// Push a single non-blocking `phone_mcp.vd_state` MCP `notifications/message` to one `/mcp/act` peer
    /// (pruning the peer automatically if sending fails).
    #[allow(deprecated)]
    pub fn push_vd_state_to_single_act_peer(
        &self,
        peer_id: u64,
        peer: Peer<RoleServer>,
        active_displays: Vec<VirtualDisplayInfo>,
        act_paused: bool,
    ) {
        if peer.is_transport_closed() {
            self.act_mcp_peers
                .lock()
                .retain(|(id, _, _)| *id != peer_id);
            return;
        }
        let (preview_open_seq, preview_focus_display_id) = self.preview_open_state();
        let param = Self::build_vd_state_logging_param(
            &active_displays,
            act_paused,
            preview_open_seq,
            preview_focus_display_id,
        );
        let registry = self.act_mcp_peers.clone();
        tokio::spawn(async move {
            match tokio::time::timeout(Duration::from_secs(2), peer.notify_logging_message(param))
                .await
            {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    tracing::debug!(peer_id, error = %e, "pruning failed /mcp/act SSE peer");
                    registry.lock().retain(|(id, _, _)| *id != peer_id);
                }
                Err(_) => {
                    tracing::debug!(
                        peer_id,
                        "timed out pushing phone_mcp.vd_state notification to /mcp/act peer"
                    );
                }
            }
        });
    }

    /// Non-blocking broadcast of `phone_mcp.vd_state` to all active `/mcp/act` MCP peers.
    pub fn broadcast_vd_state_to_act_peers(
        &self,
        active_displays: Vec<VirtualDisplayInfo>,
        act_paused: bool,
    ) {
        let peers: Vec<ActPeer> = {
            let mut guard = self.act_mcp_peers.lock();
            guard.retain(|(_, p, _)| !p.is_transport_closed());
            guard.clone()
        };
        if peers.is_empty() {
            return;
        }
        for (peer_id, peer, identity_scope) in peers {
            let scoped = self.for_identity(identity_scope);
            let owned = scoped.active_vds();
            let visible = active_displays
                .iter()
                .filter_map(|vd| {
                    let id = vd.display_id?;
                    let entry = owned.iter().find(|e| e.display_id == id)?;
                    Some(scoped.entry_to_vd_info(entry, vd.foreground_pkg.clone()))
                })
                .collect();
            scoped.push_vd_state_to_single_act_peer(peer_id, peer, visible, act_paused);
        }
    }

    /// Read the current per-VD monotonic `app_epoch` (bumped on every launch/relaunch/VdAppReady).
    pub fn vd_app_epoch(&self, display_id: u32) -> Option<u64> {
        if display_id == 0 {
            return None;
        }
        let cur_gen = self.android.worker_generation();
        self.vds
            .read()
            .get(&display_id)
            .filter(|vd| vd.worker_gen == cur_gen)
            .map(|vd| vd.app_epoch)
    }

    /// Mark an active managed VirtualDisplay as having no running foreground task (e.g. root Activity
    /// finished after Back), clearing stale snapshots & gate cache while preserving `foreground_pkg` for relaunch.
    pub fn mark_vd_app_exited(&self, display_id: u32) -> bool {
        self.mark_vd_app_exited_inner(display_id, None)
    }

    /// Epoch-guarded variant of `mark_vd_app_exited` used by delayed post-`KEYCODE_BACK` probes:
    /// becomes a guaranteed no-op if a newer launch/relaunch/`VdAppReady` bumped `app_epoch`.
    pub fn mark_vd_app_exited_if_epoch(&self, display_id: u32, expected_epoch: u64) -> bool {
        self.mark_vd_app_exited_inner(display_id, Some(expected_epoch))
    }

    fn mark_vd_app_exited_inner(&self, display_id: u32, expected_epoch: Option<u64>) -> bool {
        if display_id == 0 {
            return false;
        }
        let cur_gen = self.android.worker_generation();
        let changed = {
            let mut guard = self.vds.write();
            let Some(vd) = guard.get_mut(&display_id) else {
                return false;
            };
            if vd.worker_gen != cur_gen || !self.can_see(&vd.owner) {
                return false;
            }
            if let Some(exp) = expected_epoch
                && vd.app_epoch != exp
            {
                return false;
            }
            let was_exited = vd.app_exited;
            vd.app_exited = true;
            !was_exited
        };
        if changed {
            self.snapshots.clear_display(display_id);
            self.clear_vd_gate_cache(Some(display_id));
        }
        changed
    }

    /// Relaunch the VirtualDisplay's last known `foreground_pkg` onto the same `display_id` after exit,
    /// enforcing `!act_paused`, lockscreen / CE policy (`allow_lockscreen_vd`), Layer 1 deny-list,
    /// Display 0 `FOREGROUND_CONFLICT`, and cross-VD `VD_APP_CONFLICT`.
    pub async fn relaunch_vd_app(&self, display_id: u32) -> Result<String> {
        self.relaunch_checked(display_id, None).await
    }

    pub(crate) async fn relaunch_checked(
        &self,
        display_id: u32,
        viewer: Option<&ManagedVdEntry>,
    ) -> Result<String> {
        self.relaunch_authorized(
            display_id,
            viewer.map(ManagedVdEntry::prepare_change).transpose()?,
            None,
        )
        .await
    }

    pub(crate) async fn relaunch_authorized(
        &self,
        display_id: u32,
        viewer: Option<DisplayChange<'_>>,
        commit: Option<&ActCommit>,
    ) -> Result<String> {
        let _launch = self.launch_lock.lock().await;
        if self.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
        }
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: cannot relaunch on primary display 0");
        }
        let Some(vd) = self.active_vd(display_id) else {
            bail!("{}", self.format_inactive_vd_error(display_id));
        };
        if let Some(expected) = viewer {
            vd.check_viewer_target(expected.display)?;
        }
        let pkg = vd
            .foreground_pkg
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow!(
                    "NO_PREVIOUS_APP: virtual display {display_id} has no recorded package to relaunch"
                )
            })?
            .to_string();
        if safety::is_hard_denied_package(&pkg)
            || pkg == phone_mcp_core::config::DEFAULT_VDHOST_PACKAGE
        {
            bail!("BLOCKED_SENSITIVE_CONTEXT: cannot relaunch deny-listed package '{pkg}'");
        }
        self.for_identity(vd.owner.clone()).check_app(&pkg)?;
        self.check_tracked_vd_app_conflict(&pkg, Some(display_id))?;

        let other_vd_ids: Vec<u32> = self
            .all_vd_ids_for_conflict_check()
            .into_iter()
            .filter(|&id| id != display_id)
            .collect();

        #[cfg(test)]
        let mock_d0 = self
            .test_window_states
            .lock()
            .as_ref()
            .and_then(|m| m.get(&0).cloned());
        #[cfg(not(test))]
        let mock_d0: Option<gate::DeviceWindowState> = None;

        // Enforce lockscreen & FBE CE-unlocked policy before launching onto display_id!
        let allow_lockscreen = self.effective_vd_allow_lockscreen(display_id);
        if let Some(ref d0) = mock_d0 {
            if !d0.ce_unlocked {
                bail!("BLOCKED_SENSITIVE_CONTEXT: device is pre-first-unlock (FBE CE locked)");
            }
            if !allow_lockscreen && d0.locked {
                bail!("{}", gate::LOCKSCREEN_VD_DISABLED_MSG);
            }
            gate::check_main_display_foreground_conflict(d0, &pkg)?;
        } else {
            if !gate::probe_ce_unlocked().await {
                bail!("BLOCKED_SENSITIVE_CONTEXT: device is pre-first-unlock (FBE CE locked)");
            }
            if !allow_lockscreen && gate::probe_keyguard_locked().await {
                bail!("{}", gate::LOCKSCREEN_VD_DISABLED_MSG);
            }
            gate::probe_and_check_launch_conflicts(&pkg, display_id, &other_vd_ids).await?;
        }

        let turn = if viewer.is_some() {
            vd.input
                .turn
                .clone()
                .try_lock_owned()
                .context("INPUT_BUSY")?
        } else {
            self.human_turn(&vd).await?
        };
        if self.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER");
        }
        if let Some(commit) = commit {
            commit.check_lifecycle(self)?;
        }
        // Bump per-VD app_epoch BEFORE launching so any in-flight 350ms post-Back probe is invalidated immediately!
        {
            let mut guard = self.vds.write();
            let entry = guard.get_mut(&display_id).context("DISPLAY_CHANGED")?;
            if let Some(change) = viewer {
                change.check(entry, *turn)?;
                anyhow::ensure!(!entry.human_locked, "VD_HUMAN_LOCKED");
                anyhow::ensure!(
                    entry.worker_gen == self.android.worker_generation(),
                    "DISPLAY_CHANGED"
                );
            }
            entry.advance_app_epoch();
        }

        let handled_by_test = {
            #[cfg(test)]
            {
                let mut guard = self.test_relaunch_log.lock();
                if let Some(ref mut log) = *guard {
                    log.push((display_id, pkg.clone()));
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
            self.android.launch_app(&pkg, None, display_id).await?;
        }
        drop(turn);
        if !handled_by_test {
            let _ = self
                .wait_for_vd_app_ready(display_id, &pkg, Duration::from_millis(1_500))
                .await;
        }

        {
            let mut guard = self.vds.write();
            if let Some(entry) = guard.get_mut(&display_id) {
                entry.app_exited = false;
                entry.advance_app_epoch();
                entry.last_used_ms = now_epoch_ms();
            }
        }
        self.snapshots.clear_display(display_id);
        self.clear_vd_gate_cache(Some(display_id));
        let _ = self.write_health_file().await;
        self.notify_vd_state_changed().await;
        Ok(pkg)
    }

    /// Populate/refresh localized app label & adaptive icon PNG for `display_id` (cached by package).
    /// Never fetches icons for Layer 1 hard-denied packages.
    /// Returns `true` if foreground package, app label, or icon metadata changed on `display_id`.
    pub async fn refresh_vd_app_metadata(&self, display_id: u32, pkg: &str) -> bool {
        let pkg = pkg.trim();
        if display_id == 0 || pkg.is_empty() || safety::is_hard_denied_package(pkg) {
            return false;
        }
        let needs_update = {
            let guard = self.vds.read();
            guard.get(&display_id).is_some_and(|vd| {
                vd.foreground_pkg.as_deref() != Some(pkg) || vd.icon_sha256.is_none()
            })
        };
        if !needs_update {
            return false;
        }

        let cached = {
            let cache = self.icon_cache.read();
            cache.get(pkg).cloned()
        };
        let resolved = match cached {
            Some(c) => Some(c),
            None if self.android.is_worker_running().await => {
                match self.android.fetch_app_icon(pkg).await {
                    Ok(icon) => {
                        let entry = CachedAppIcon {
                            label: icon.label,
                            icon_sha256: icon.icon_sha256,
                            icon_png_b64: icon.icon_png_b64,
                        };
                        self.icon_cache
                            .write()
                            .insert(pkg.to_string(), entry.clone());
                        Some(entry)
                    }
                    Err(e) => {
                        tracing::debug!(package = pkg, error = %e, "app-icon fetch skipped");
                        None
                    }
                }
            }
            None => None,
        };

        let (changed, fg_changed) = {
            let mut guard = self.vds.write();
            if let Some(vd) = guard.get_mut(&display_id) {
                let mut changed = false;
                let mut fg_changed = false;
                if vd.foreground_pkg.as_deref() != Some(pkg) {
                    vd.foreground_pkg = Some(pkg.to_string());
                    vd.advance_app_epoch();
                    changed = true;
                    fg_changed = true;
                }
                if vd.app_exited {
                    vd.app_exited = false;
                    vd.advance_app_epoch();
                    changed = true;
                }
                if let Some(meta) = resolved {
                    if vd.app_label.as_deref() != Some(meta.label.as_str()) {
                        vd.app_label = Some(meta.label);
                        changed = true;
                    }
                    if vd.icon_sha256.as_deref() != Some(meta.icon_sha256.as_str()) {
                        vd.icon_sha256 = Some(meta.icon_sha256);
                        changed = true;
                    }
                    if vd.icon_png_b64.as_deref() != Some(meta.icon_png_b64.as_str()) {
                        vd.icon_png_b64 = Some(meta.icon_png_b64);
                        changed = true;
                    }
                } else if vd.app_label.is_none() {
                    vd.app_label = Some(pkg.to_string());
                    changed = true;
                }
                (changed, fg_changed)
            } else {
                (false, false)
            }
        };
        if fg_changed {
            self.clear_vd_gate_cache(Some(display_id));
        }
        changed
    }

    pub fn inactive_vd_info(&self) -> VirtualDisplayInfo {
        VirtualDisplayInfo {
            layout_id: None,
            active: false,
            display_id: None,
            name: String::new(),
            width: None,
            height: None,
            dpi: None,
            foreground_pkg: None,
            app_label: None,
            icon_sha256: None,
            idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
            allow_lockscreen_vd: self.kill_switch().allow_lockscreen_vd,
            human_locked: false,
            human_yield_remaining_ms: 0,
            app_exited: false,
        }
    }

    pub fn entry_to_vd_info(
        &self,
        entry: &ManagedVdEntry,
        foreground_pkg: Option<String>,
    ) -> VirtualDisplayInfo {
        let mut info = self.local_vd_info(entry, foreground_pkg);
        if entry.input.help.is_some()
            || self.is_identity_scoped()
                && info.foreground_pkg.as_ref().is_some_and(|pkg| {
                    self.check_app(pkg).is_err() || safety::is_capture_denied_package(pkg)
                })
        {
            // Do not disclose app changes to the viewer, MCP list or events.
            info.foreground_pkg = None;
            info.app_label = None;
            info.icon_sha256 = None;
            info.human_locked = true;
        }
        info
    }

    fn local_vd_info(
        &self,
        entry: &ManagedVdEntry,
        foreground_pkg: Option<String>,
    ) -> VirtualDisplayInfo {
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd && entry.allow_lockscreen_vd;
        let human_yield_remaining_ms = entry
            .human_yield_until_ms
            .saturating_sub(now_epoch_ms())
            .max(0) as u64;
        VirtualDisplayInfo {
            layout_id: entry.input.layout_id.clone(),
            active: true,
            display_id: Some(entry.display_id),
            name: entry.name.clone(),
            width: Some(entry.width),
            height: Some(entry.height),
            dpi: Some(entry.dpi),
            foreground_pkg: foreground_pkg.or_else(|| entry.foreground_pkg.clone()),
            app_label: entry.app_label.clone(),
            icon_sha256: entry.icon_sha256.clone(),
            idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
            allow_lockscreen_vd: allow_lockscreen,
            human_locked: entry.human_locked,
            human_yield_remaining_ms,
            app_exited: entry.app_exited,
        }
    }

    pub fn virtual_displays_snapshot(
        &self,
        fg_map: &HashMap<u32, String>,
    ) -> Vec<VirtualDisplayInfo> {
        self.active_vds()
            .into_iter()
            .map(|e| {
                let fg = fg_map.get(&e.display_id).cloned();
                self.entry_to_vd_info(&e, fg)
            })
            .collect()
    }

    pub async fn collect_vd_state_snapshot(&self) -> (Vec<ManagedVdEntry>, HashMap<u32, String>) {
        let entries = self.active_vds();
        let ids: Vec<u32> = entries.iter().map(|e| e.display_id).collect();
        let fg_map = if ids.is_empty() {
            HashMap::new()
        } else {
            gate::probe_foreground_pkgs_for_displays(&ids).await
        };
        for (&did, pkg) in &fg_map {
            self.refresh_vd_app_metadata(did, pkg).await;
        }
        (self.active_vds(), fg_map)
    }

    fn send_vd_state_event_to_role(
        &self,
        role: PeerRole,
        entries: &[ManagedVdEntry],
        fg_map: &HashMap<u32, String>,
    ) {
        let ks = self.kill_switch();
        let active_displays: Vec<VirtualDisplayInfo> = entries
            .iter()
            .map(|e| self.local_vd_info(e, fg_map.get(&e.display_id).cloned()))
            .collect();

        match role {
            PeerRole::Capture => (),
            PeerRole::Bridge => {
                let tx_opt = self.bridge_push_tx.read().clone();
                if let Some(tx) = tx_opt {
                    // NEVER attach icon PNG bytes on PeerRole::Bridge
                    let _ = tx.send(IpcMessage::VdStateEvent {
                        active_displays,
                        vd_bubble_enabled: ks.vd_bubble_enabled,
                        act_paused: ks.act_paused,
                        icons: BTreeMap::new(),
                    });
                }
            }
            PeerRole::VdHost => {
                // Hold vdhost_sent_icons mutex across dedup + unbounded channel send
                // so concurrent pushes never race or duplicate icons on the wire.
                let mut sent = self.vdhost_sent_icons.lock();
                let tx_opt = self.vdhost_push_tx.read().clone();
                if let Some(tx) = tx_opt {
                    let mut icons = BTreeMap::new();
                    for e in entries {
                        if let (Some(sha), Some(b64)) = (&e.icon_sha256, &e.icon_png_b64)
                            && !sha.is_empty()
                            && !b64.is_empty()
                            && !sent.contains(sha)
                        {
                            icons.insert(sha.clone(), b64.clone());
                        }
                    }
                    let newly_sent: Vec<String> = icons.keys().cloned().collect();
                    let ev = IpcMessage::VdStateEvent {
                        active_displays,
                        vd_bubble_enabled: ks.vd_bubble_enabled,
                        act_paused: ks.act_paused,
                        icons,
                    };
                    if tx.send(ev).is_ok() {
                        for sha in newly_sent {
                            sent.insert(sha);
                        }
                    }
                }
            }
        }
    }

    /// Push an immediate `VdStateEvent` to one peer (e.g. right after handshake).
    pub async fn send_vd_state_to_peer(&self, role: PeerRole) {
        let (entries, fg_map) = self.collect_vd_state_snapshot().await;
        self.send_vd_state_event_to_role(role, &entries, &fg_map);
    }

    /// Proactively fan out `VdStateEvent` to connected IPC peers (`Bridge` without icons,
    /// `VdHost` with per-connection deduplicated icons), push `phone_mcp.vd_state`
    /// SSE notifications to all initialized `/mcp/act` MCP peers, AND broadcast to
    /// `GET /internal/vd/events` SSE subscribers (all non-blocking).
    pub async fn notify_vd_state_changed(&self) {
        // The two local phone peers always manage the complete pool. Network
        // subscribers get a filtered snapshot for their own certificate pair.
        self.for_identity(None).notify_phone_and_subscribers().await;
    }

    async fn notify_phone_and_subscribers(&self) {
        let has_bridge = self.bridge_push_tx.read().is_some();
        let has_vdhost = self.vdhost_push_tx.read().is_some();
        let has_act_peers = {
            let mut guard = self.act_mcp_peers.lock();
            guard.retain(|(_, p, _)| !p.is_transport_closed());
            !guard.is_empty()
        };
        let has_vd_events = self.vd_events_tx.receiver_count() > 0;
        if !has_bridge && !has_vdhost && !has_act_peers && !has_vd_events {
            return;
        }
        let (entries, fg_map) = self.collect_vd_state_snapshot().await;
        if has_bridge {
            self.send_vd_state_event_to_role(PeerRole::Bridge, &entries, &fg_map);
        }
        if has_vdhost {
            self.send_vd_state_event_to_role(PeerRole::VdHost, &entries, &fg_map);
        }
        if has_act_peers {
            let active_displays: Vec<VirtualDisplayInfo> = entries
                .iter()
                .map(|e| self.entry_to_vd_info(e, fg_map.get(&e.display_id).cloned()))
                .collect();
            let act_paused = self.kill_switch().act_paused;
            self.broadcast_vd_state_to_act_peers(active_displays, act_paused);
        }
        if has_vd_events {
            let (screen_on, locked) = self.probe_display0_screen_and_lock().await;
            let json = self.format_vd_events_json(&entries, &fg_map, screen_on, locked);
            let _ = self.vd_events_tx.send(json);
        }
    }

    // A frozen Android peer can retain an authenticated socket while its
    // Bubble notification stays visible. Wake it to consume pending removals.
    pub fn wake_bubble_host(&self) {
        if self.vdhost_info().connected {
            let android = self.android.clone();
            tokio::spawn(async move {
                if let Err(e) = android.wake_vdhost_service().await {
                    tracing::debug!(error = %e, "could not wake VD Host for Bubble update");
                }
            });
        }
    }

    async fn prepare_vd_host(&self, created: bool) {
        // Bootstrap live IVdSurface IBinder BEFORE broadcasting VdStateEvent so VdHost
        // already holds the zero-copy GPU Surface host when the Bubble appears.
        if self.vdhost_info().connected {
            // The IPC session can survive Android freezing the idle process.
            // Wake it for a new Bubble even when the socket remains connected.
            if created
                && self.kill_switch().vd_bubble_enabled
                && let Err(e) = self.android.wake_vdhost_service().await
            {
                tracing::debug!(error = %e, "could not wake VD Host before Bubble delivery");
            }
            if let Err(e) = self.ensure_surface_host_registered().await {
                tracing::warn!(error = %e, "register-surface-host after vd-create failed");
            }
        } else {
            // Best-effort wakeup of headless io.local.vdhost + immediate supervisor backoff interrupt
            self.wake_vdhost_supervisor();
            let android = self.android.clone();
            tokio::spawn(async move {
                if let Err(e) = android.wake_vdhost_service().await {
                    tracing::debug!(error = %e, "best-effort vdhost wakeup on vd-create skipped");
                }
            });
        }
    }

    #[cfg(test)]
    async fn create_or_get_vd(
        &self,
        name: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
        dpi: Option<u32>,
    ) -> Result<(VirtualDisplayInfo, Vec<VirtualDisplayInfo>, bool)> {
        self.create_authorized(name, width, height, dpi, None).await
    }

    /// Create or reuse a named VirtualDisplay in the 3-VD pool via warm `ShellHelper`.
    /// Omitted `width`/`height`/`dpi` preserve an existing same-name VD's live (e.g. Bubble-resized)
    /// dimensions rather than tearing it down and recreating it.
    pub(crate) async fn create_authorized(
        &self,
        name: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
        dpi: Option<u32>,
        authorized: Option<(&ActCommit, Option<DisplayChange<'_>>)>,
    ) -> Result<(VirtualDisplayInfo, Vec<VirtualDisplayInfo>, bool)> {
        let _lifecycle = self.vd_lifecycle.lock().await;
        if self.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER");
        }
        let clean_name = sanitize_vd_name(name);
        let worker_name = self.worker_vd_name(&clean_name)?;
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd;

        // Enforce 3-VD pool cap and human-control lock/yield before invoking ShellHelper:
        // if an existing same-name VD would be destroyed+recreated due to differing dimensions or flags,
        // prevent bypassing VD_HUMAN_LOCKED / HUMAN_ACTIVE_YIELD via resize-recreate.
        let existing = self.for_identity(None).active_vds();
        let same_name = existing
            .iter()
            .find(|e| e.owner == self.identity_scope && e.name == clean_name);
        let turn = same_name
            .map(|e| e.input.turn.clone().try_lock_owned().context("INPUT_BUSY"))
            .transpose()?;
        if let Some((commit, expected)) = authorized {
            commit.check_lifecycle(self)?;
            match (same_name, expected) {
                (None, None) => (),
                (Some(now), Some(old)) => {
                    let current = self.active_vd(now.display_id).context("DISPLAY_CHANGED")?;
                    old.check(&current, *turn.as_deref().context("DISPLAY_CHANGED")?)?;
                }
                _ => bail!("DISPLAY_CHANGED"),
            }
        }
        let (w, h, d) = resolve_vd_create_dims(same_name, width, height, dpi);
        if let Some(existing_vd) = same_name {
            if existing_vd.input.help.is_some() {
                bail!("OWNER_ASSISTANCE");
            }
            let would_recreate = existing_vd.width != w
                || existing_vd.height != h
                || existing_vd.dpi != d
                || existing_vd.allow_lockscreen_vd != allow_lockscreen;
            if would_recreate {
                self.check_vd_human_control(existing_vd.display_id)?;
            }
        } else if existing.len() >= MAX_VIRTUAL_DISPLAYS {
            bail!(
                "MAX_VIRTUAL_DISPLAYS_REACHED (max {MAX_VIRTUAL_DISPLAYS}): destroy an existing virtual display before creating '{clean_name}'"
            );
        }

        let resp = self
            .android
            .vd_create(&worker_name, w, h, d, allow_lockscreen)
            .await?;
        let display_id = resp
            .display_id
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("ShellHelper vd-create returned invalid display_id"))?;
        let actual_name = if self.is_identity_scoped() || resp.name.trim().is_empty() {
            clean_name
        } else {
            resp.name.trim().to_string()
        };
        let actual_w = resp.width.unwrap_or(w);
        let actual_h = resp.height.unwrap_or(h);
        let actual_d = resp.dpi.unwrap_or(d);

        let previous = self.active_vd(display_id).filter(|_| !resp.created);
        let prev_entry = previous.as_ref();
        let existing_seq = prev_entry.map(|e| e.created_seq).unwrap_or(0);

        let mut entry = ManagedVdEntry {
            owner: self.identity_scope.clone(),
            display_id,
            name: actual_name,
            width: prev_entry.map_or(actual_w, |v| v.width),
            height: prev_entry.map_or(actual_h, |v| v.height),
            dpi: prev_entry.map_or(actual_d, |v| v.dpi),
            allow_lockscreen_vd: resp.allow_lockscreen,
            foreground_pkg: prev_entry.and_then(|e| e.foreground_pkg.clone()),
            app_label: prev_entry.and_then(|e| e.app_label.clone()),
            icon_sha256: prev_entry.and_then(|e| e.icon_sha256.clone()),
            icon_png_b64: prev_entry.and_then(|e| e.icon_png_b64.clone()),
            input: prev_entry.map(|v| v.input.clone()).unwrap_or_default(),
            human_yield_until_ms: prev_entry.map(|e| e.human_yield_until_ms).unwrap_or(0),
            human_locked: prev_entry.is_some_and(|e| e.human_locked),
            app_exited: prev_entry.is_some_and(|e| e.app_exited),
            app_epoch: prev_entry.map(|e| e.app_epoch.wrapping_add(1)).unwrap_or(0),
            last_used_ms: now_epoch_ms(),
            worker_gen: self.android.worker_generation(),
            created_seq: existing_seq,
        };
        if entry.update_layout(actual_w, actual_h, actual_d) {
            self.snapshots.clear_display(display_id);
        }
        self.insert_vd_entry(entry)?;
        drop(turn);

        self.prepare_vd_host(resp.created).await;
        let _ = self.write_health_file().await;
        self.notify_vd_state_changed().await;

        let ids = self.active_vd_ids();
        let fg_map = gate::probe_foreground_pkgs_for_displays(&ids).await;
        let all = self.virtual_displays_snapshot(&fg_map);
        let target = all
            .iter()
            .find(|v| v.display_id == Some(display_id))
            .cloned()
            .unwrap_or_else(|| self.inactive_vd_info());
        Ok((target, all, resp.created))
    }

    /// Reconcile local 3-VD pool against live `ShellHelper` `vd-list` and probe foreground packages.
    pub async fn sync_vd_list(&self) -> Vec<VirtualDisplayInfo> {
        let _lifecycle = self.vd_lifecycle.lock().await;
        let local = self.for_identity(None).active_vds();
        if !local.is_empty() {
            let mut changed = false;
            match self.android.vd_list_if_running().await {
                Ok(Some(info)) if info.ok => {
                    let live_list: Vec<(u32, String, u32, u32, u32, bool)> =
                        if !info.displays.is_empty() {
                            info.displays
                                .into_iter()
                                .filter(|d| d.display_id > 0)
                                .map(|d| {
                                    (
                                        d.display_id,
                                        d.name,
                                        d.width,
                                        d.height,
                                        d.dpi,
                                        d.allow_lockscreen,
                                    )
                                })
                                .collect()
                        } else if info.active
                            && let Some(did) = info.display_id.filter(|&id| id > 0)
                        {
                            vec![(
                                did,
                                DEFAULT_VD_NAME.to_string(),
                                info.width.unwrap_or(1080),
                                info.height.unwrap_or(2340),
                                info.dpi.unwrap_or(440),
                                info.allow_lockscreen,
                            )]
                        } else {
                            Vec::new()
                        };

                    let live_ids: std::collections::HashSet<u32> =
                        live_list.iter().map(|t| t.0).collect();
                    let cur_gen = self.android.worker_generation();
                    {
                        let mut guard = self.vds.write();
                        let before = guard.len();
                        guard.retain(|id, _| live_ids.contains(id));
                        if guard.len() != before {
                            changed = true;
                        }
                        for (did, name, w, h, dpi, allow_ls) in live_list {
                            if let Some(entry) =
                                guard.get_mut(&did).filter(|e| e.worker_gen == cur_gen)
                            {
                                if entry.update_layout(w, h, dpi) {
                                    self.clear_vd_gate_cache(Some(did));
                                    self.snapshots.clear_display(did);
                                    changed = true;
                                }
                                if entry.owner.is_none() && !name.is_empty() {
                                    entry.name = name;
                                }
                                // A list can revoke isolation but cannot establish it.
                                entry.allow_lockscreen_vd &= allow_ls;
                                continue;
                            }
                            self.snapshots.clear_display(did);
                            changed = true;
                            guard.insert(
                                did,
                                ManagedVdEntry {
                                    display_id: did,
                                    owner: None,
                                    name: if name.is_empty() {
                                        DEFAULT_VD_NAME.to_owned()
                                    } else {
                                        name
                                    },
                                    width: w,
                                    height: h,
                                    dpi,
                                    allow_lockscreen_vd: false,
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
                                    worker_gen: cur_gen,
                                    created_seq: self.vd_seq.fetch_add(1, Ordering::Relaxed),
                                },
                            );
                        }
                    }
                    for e in &local {
                        if !live_ids.contains(&e.display_id) {
                            self.snapshots.clear_display(e.display_id);
                        }
                    }
                }
                Ok(None) | Ok(Some(_)) | Err(_) => {
                    let mut guard = self.vds.write();
                    if !guard.is_empty() {
                        guard.clear();
                        changed = true;
                    }
                    self.snapshots.clear_non_primary_displays();
                }
            }
            if changed {
                let _ = self.write_health_file().await;
                self.notify_vd_state_changed().await;
            }
        }

        let ids = self.active_vd_ids();
        let fg_map = gate::probe_foreground_pkgs_for_displays(&ids).await;
        self.virtual_displays_snapshot(&fg_map)
    }

    /// Destroy one VirtualDisplay by ID (or the sole active VD if `display_id` is `None`).
    /// Rejects with a clear error if >1 VD is active and `display_id` is omitted.
    /// `remove_task`: `false` for Display 0 task handoff (keeps user's task alive on Display 0);
    /// `true` for explicit Bubble dismiss / `Disable_Bubble` / Agent destroy / idle reap.
    pub async fn destroy_vd_by_id(
        &self,
        display_id: Option<u32>,
        remove_task: bool,
        reason: VdCloseReason,
    ) -> Result<(bool, Vec<VirtualDisplayInfo>)> {
        self.destroy_checked(display_id, remove_task, reason, None)
            .await
    }

    pub(crate) async fn destroy_checked(
        &self,
        display_id: Option<u32>,
        remove_task: bool,
        reason: VdCloseReason,
        viewer: Option<&ManagedVdEntry>,
    ) -> Result<(bool, Vec<VirtualDisplayInfo>)> {
        self.destroy_inner(
            display_id,
            remove_task,
            reason,
            viewer.map(ManagedVdEntry::prepare_change).transpose()?,
            None,
        )
        .await
    }

    pub(crate) async fn destroy_authorized(
        &self,
        expected: DisplayChange<'_>,
        reason: VdCloseReason,
        commit: &ActCommit,
    ) -> Result<(bool, Vec<VirtualDisplayInfo>)> {
        self.destroy_inner(
            Some(expected.display.display_id),
            true,
            reason,
            Some(expected),
            Some(commit),
        )
        .await
    }

    async fn destroy_inner(
        &self,
        display_id: Option<u32>,
        remove_task: bool,
        reason: VdCloseReason,
        viewer: Option<DisplayChange<'_>>,
        commit: Option<&ActCommit>,
    ) -> Result<(bool, Vec<VirtualDisplayInfo>)> {
        let _lifecycle = self.vd_lifecycle.lock().await;
        let target_id = match display_id {
            Some(0) => bail!("INVALID_DISPLAY_ID: cannot destroy primary physical display 0"),
            Some(id) => id,
            None => {
                let active = self.active_vds();
                match active.len() {
                    0 => return Ok((false, Vec::new())),
                    1 => active[0].display_id,
                    _ => {
                        let ids: Vec<u32> = active.iter().map(|e| e.display_id).collect();
                        bail!(
                            "MULTIPLE_VIRTUAL_DISPLAYS_ACTIVE: specify display_id (active: {ids:?}) or use op=\"destroy_all\""
                        );
                    }
                }
            }
        };

        if !self.can_access_display(target_id) {
            bail!("INVALID_DISPLAY_ID");
        }
        // Lock order is lifecycle then input. Drain an already submitted
        // operation before removal and reject queued clients after removal.
        let turn = if let Some(vd) = self.active_vd(target_id) {
            if let Some(expected) = viewer {
                vd.check_viewer_target(expected.display)?;
            }
            if vd.input.help.is_some()
                && (self.is_identity_scoped() || reason == VdCloseReason::IdleExpired)
            {
                bail!("OWNER_ASSISTANCE");
            }
            // A delayed remote destroy must never interrupt a newer gesture.
            // Local teardown still drains an in-flight Android dispatch.
            let guard = if viewer.is_some() {
                vd.input
                    .turn
                    .clone()
                    .try_lock_owned()
                    .context("INPUT_BUSY")?
            } else {
                self.interrupt_input(&vd).await?.0
            };
            if self.is_identity_scoped() && reason == VdCloseReason::ExplicitDestroy {
                self.check_vd_human_control(target_id)?;
            }
            Some(guard)
        } else {
            None
        };
        if let Some(commit) = commit {
            commit.check_lifecycle(self)?;
        }
        let removed_entry = {
            let mut guard = self.vds.write();
            if let Some(change) = viewer {
                let current = guard.get(&target_id).context("DISPLAY_CHANGED")?;
                change.check(current, *turn.as_deref().context("DISPLAY_CHANGED")?)?;
                anyhow::ensure!(!current.human_locked, "VD_HUMAN_LOCKED");
                anyhow::ensure!(
                    current.worker_gen == self.android.worker_generation(),
                    "DISPLAY_CHANGED"
                );
            }
            let removed = guard.remove(&target_id);
            // Publish the handoff before releasing the display lock. A concurrent
            // waiter or launcher must not see a gap between the two states.
            if let Some(entry) = &removed {
                self.record_vd_tombstone(entry, reason);
            }
            removed
        };
        let stream_reason = if matches!(reason, VdCloseReason::ClosedByPause) {
            StreamStopReason::SensitiveOrPaused
        } else {
            StreamStopReason::VdDestroyed
        };
        self.cancel_vd_stream(target_id, stream_reason);
        self.clear_vd_gate_cache(Some(target_id));
        {
            let mut focus = self.preview_focus_display_id.write();
            if *focus == Some(target_id) {
                *focus = None;
            }
        }
        if removed_entry
            .as_ref()
            .is_some_and(|entry| entry.input.help.is_some())
        {
            self.approvals_changed();
        }
        drop(turn);
        let had_local = removed_entry.is_some();
        self.snapshots.clear_display(target_id);
        self.vd_ready_notify.notify_waiters();

        #[cfg(test)]
        {
            if let Some(ref mut log) = *self.test_destroy_log.lock() {
                log.push((Some(target_id), remove_task));
            }
        }

        let worker_destroyed = match self.android.vd_destroy_one(target_id, remove_task).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(
                    display_id = target_id,
                    remove_task,
                    error = %e,
                    "ShellHelper vd-destroy returned error; local pool entry cleared"
                );
                false
            }
        };

        let changed = had_local || worker_destroyed;
        if changed {
            let _ = self.write_health_file().await;
            self.wake_bubble_host();
            self.notify_vd_state_changed().await;
        }
        let ids = self.active_vd_ids();
        let fg_map = gate::probe_foreground_pkgs_for_displays(&ids).await;
        Ok((changed, self.virtual_displays_snapshot(&fg_map)))
    }

    /// Destroy ALL active VirtualDisplays cleanly (idempotent), recording `reason` tombstones.
    pub async fn destroy_all_vds(&self, remove_task: bool, reason: VdCloseReason) -> Result<usize> {
        if self.is_identity_scoped() {
            let mut count = 0;
            for id in self.active_vd_ids() {
                let (changed, _) = self.destroy_vd_by_id(Some(id), remove_task, reason).await?;
                count += usize::from(changed);
            }
            return Ok(count);
        }
        // Same lock order as MCP create. No concurrent launch can claim a
        // package between removing the old display and registering the new one.
        let changing_policy = reason == VdCloseReason::LockscreenPolicyChanged;
        let _launch = if changing_policy {
            Some(self.launch_lock.lock().await)
        } else {
            None
        };
        let _lifecycle = self.vd_lifecycle.lock().await;
        let stream_reason = if changing_policy || reason == VdCloseReason::ClosedByPause {
            StreamStopReason::SensitiveOrPaused
        } else {
            StreamStopReason::VdDestroyed
        };
        self.cancel_all_vd_streams(stream_reason);
        self.clear_vd_gate_cache(None);
        *self.preview_focus_display_id.write() = None;

        let removed_entries: Vec<ManagedVdEntry> = {
            let mut guard = self.vds.write();
            let mut entries: Vec<ManagedVdEntry> = guard.drain().map(|(_, e)| e).collect();
            entries.sort_by_key(|e| e.created_seq);
            entries
        };
        // Removal makes further dispatch impossible. Drain each outstanding
        // input before asking Android to destroy or re-create the pool.
        for entry in &removed_entries {
            drop(entry.input.turn.lock().await);
        }
        let local_count = removed_entries.len();
        if removed_entries.iter().any(|v| v.input.help.is_some()) {
            self.approvals_changed();
        }
        for entry in &removed_entries {
            self.record_vd_tombstone(entry, reason);
        }
        self.snapshots.clear_non_primary_displays();
        self.vd_ready_notify.notify_waiters();

        #[cfg(test)]
        {
            if let Some(ref mut log) = *self.test_destroy_log.lock() {
                log.push((None, remove_task));
            }
        }

        let mut restore = Vec::new();
        if changing_policy && let Ok(permit) = self.act_permit() {
            for entry in &removed_entries {
                if !permit.is_cancelled() && self.can_restore_display(entry).await {
                    restore.push((entry, permit.clone()));
                }
            }
        }

        let worker_count = match self.android.vd_destroy_all(remove_task).await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(
                    remove_task,
                    error = %e,
                    "ShellHelper vd-destroy(all) returned error; local pool cleared"
                );
                0
            }
        };
        // A failed or partial teardown must not leave two copies of an app.
        // Publish the final pool once, so auto-exit viewers see the replacements.
        let mut any_restored = false;
        if worker_count == local_count {
            for (entry, permit) in restore {
                match self.restore_display(entry, &permit, None).await {
                    Ok(_) => any_restored = true,
                    Err(error) => tracing::warn!(
                        display_id = entry.display_id,
                        error = %error,
                        "could not restore display after lockscreen policy change"
                    ),
                }
            }
        }
        let destroyed = local_count.max(worker_count);
        if destroyed > 0 {
            if any_restored {
                self.prepare_vd_host(true).await;
            } else {
                self.wake_bubble_host();
            }
            let _ = self.write_health_file().await;
            self.notify_vd_state_changed().await;
        }
        Ok(destroyed)
    }

    /// Per-VD 600s idle auto-reaper: destroys only VDs whose individual `last_used_ms` expired.
    pub async fn reap_idle_vds(&self) -> usize {
        let now = now_epoch_ms();
        let threshold_ms = (VD_IDLE_TIMEOUT_SECS as i64) * 1_000;
        let expired: Vec<(u32, i64)> = self
            .active_vds()
            .into_iter()
            .filter_map(|vd| {
                let idle_ms = now.saturating_sub(vd.last_used_ms);
                if idle_ms >= threshold_ms && vd.input.help.is_none() {
                    Some((vd.display_id, idle_ms / 1_000))
                } else {
                    None
                }
            })
            .collect();
        let mut reaped = 0usize;
        for (did, idle_secs) in expired {
            tracing::info!(
                display_id = did,
                idle_secs,
                "VirtualDisplay idle timeout reached; destroying"
            );
            if matches!(
                self.destroy_vd_by_id(Some(did), true, VdCloseReason::IdleExpired)
                    .await,
                Ok((true, _))
            ) {
                reaped += 1;
            }
        }
        reaped
    }

    /// Ensure `ShellHelper` (UID 2000) has pushed its live `IVdSurface` `IBinder` to `io.local.vdhost`
    /// for the current `(vdhost_session, worker_gen)` pair.
    pub async fn ensure_surface_host_registered(&self) -> Result<bool> {
        let _reg_guard = self.surface_host_reg_lock.lock().await;
        if !self.vdhost_info().connected {
            return Ok(false);
        }
        let cur_gen = self.android.worker_generation();
        let sentinel = cur_gen.saturating_add(1);
        if self.surface_host_registered_gen.load(Ordering::Acquire) == sentinel {
            return Ok(false);
        }

        #[cfg(test)]
        {
            let mut hook = self.test_register_surface_calls.lock();
            if let Some(ref mut calls) = *hook {
                calls.push(cur_gen);
                self.surface_host_registered_gen
                    .store(sentinel, Ordering::Release);
                return Ok(true);
            }
        }

        self.android.register_surface_host().await?;
        let post_gen = self.android.worker_generation();
        self.surface_host_registered_gen
            .store(post_gen.saturating_add(1), Ordering::Release);
        Ok(true)
    }

    /// Update live logical dimensions for a VirtualDisplay resized to match a Bubble `SurfaceView`
    /// and invalidate its stale `SnapshotCache` so Agent `get_screen_tree`/`tap` uses fresh coords.
    pub fn update_vd_dimensions(&self, display_id: u32, width: u32, height: u32, dpi: u32) -> bool {
        if display_id == 0
            || !(240..=2160).contains(&width)
            || !(240..=4096).contains(&height)
            || !(120..=640).contains(&dpi)
        {
            return false;
        }
        let cur_gen = self.android.worker_generation();
        let changed = {
            let mut guard = self.vds.write();
            let Some(vd) = guard.get_mut(&display_id) else {
                return false;
            };
            if vd.worker_gen != cur_gen || !self.can_see(&vd.owner) {
                return false;
            }
            vd.last_used_ms = now_epoch_ms();
            vd.update_layout(width, height, dpi)
        };
        if changed {
            self.snapshots.clear_display(display_id);
            self.clear_vd_gate_cache(Some(display_id));
        }
        changed
    }

    /// Process a single unsolicited async event pushed from `ShellHelper`'s stdout demux loop.
    pub async fn handle_shell_event(&self, ev: ShellHelperEvent) {
        match ev {
            ShellHelperEvent::VdTopInsetNeeded { display_id } => {
                // A relaunch can hold the lifecycle lock while waiting for
                // VdAppReady on this same event stream.
                let state = self.clone();
                tokio::spawn(async move {
                    let _ = state.sync_task_top(display_id).await;
                });
            }
            ShellHelperEvent::VdInsetDetached {
                display_id,
                attach_token,
            } => {
                if let Some(vd) = self.active_vd(display_id) {
                    let request = phone_mcp_core::ipc::VdResizePayload {
                        display_id,
                        attach_token,
                        width: vd.width,
                        height: vd.height,
                        ime_bottom: Some(0),
                    };
                    // The worker will only clear the exact former attachment.
                    let _ = self.reflow_bubble(request, true).await;
                }
            }
            ShellHelperEvent::VdTaskHandoff {
                display_id,
                task_id,
                new_display_id,
            } => {
                if display_id > 0 && new_display_id == 0 && self.is_active_vd(display_id) {
                    tracing::info!(
                        display_id,
                        task_id,
                        new_display_id,
                        "VD task handed off to Display 0; tearing down VD with remove_task=false"
                    );
                    if let Err(e) = self
                        .destroy_vd_by_id(Some(display_id), false, VdCloseReason::HandedOffToUser)
                        .await
                    {
                        tracing::warn!(
                            display_id,
                            error = %e,
                            "failed to tear down VD after Display 0 task handoff"
                        );
                    }
                }
            }
            ShellHelperEvent::VdHumanInput { display_id } => {
                match self.record_human_input(display_id) {
                    Ok(true) => {
                        self.notify_vd_state_changed().await;
                    }
                    Ok(false) => {}
                    Err(e) => {
                        tracing::debug!(
                            display_id,
                            error = %e,
                            "ignoring vd_human_input for inactive VD"
                        );
                    }
                }
            }
            ShellHelperEvent::VdResized {
                display_id,
                width,
                height,
                dpi,
            } => {
                if self.update_vd_dimensions(display_id, width, height, dpi) {
                    tracing::debug!(
                        display_id,
                        width,
                        height,
                        dpi,
                        "updated VD dimensions from SurfaceView resize"
                    );
                    let _ = self.write_health_file().await;
                    self.notify_vd_state_changed().await;
                }
            }
            ShellHelperEvent::VdAppReady {
                display_id,
                package,
            } => {
                let pkg = package.trim();
                if display_id > 0 && !pkg.is_empty() && self.is_active_vd(display_id) {
                    self.clear_vd_gate_cache(Some(display_id));
                    if safety::is_hard_denied_package(pkg) {
                        self.cancel_vd_stream(display_id, StreamStopReason::SensitiveOrPaused);
                    }
                    let (prev_pkg, was_exited) = self
                        .active_vd(display_id)
                        .map(|vd| (vd.foreground_pkg, vd.app_exited))
                        .unwrap_or((None, false));
                    let pkg_changed = prev_pkg.as_deref() != Some(pkg);
                    if pkg_changed || was_exited {
                        self.snapshots.clear_display(display_id);
                    }
                    let meta_changed = self.refresh_vd_app_metadata(display_id, pkg).await;
                    {
                        let mut guard = self.vds.write();
                        if let Some(vd) = guard.get_mut(&display_id) {
                            vd.foreground_pkg = Some(pkg.to_string());
                            vd.app_exited = false;
                            vd.advance_app_epoch();
                            vd.last_used_ms = now_epoch_ms();
                        }
                    }
                    self.vd_ready_notify.notify_waiters();
                    if pkg_changed || meta_changed || was_exited {
                        tracing::debug!(
                            display_id,
                            package = pkg,
                            "VD app ready; refreshed metadata and pushed state"
                        );
                        let _ = self.write_health_file().await;
                        self.notify_vd_state_changed().await;
                    }
                }
            }
            ShellHelperEvent::VdAppExited { display_id } => {
                if self.mark_vd_app_exited(display_id) {
                    tracing::info!(display_id, "VD foreground app exited (task stack empty)");
                    let _ = self.write_health_file().await;
                    self.notify_vd_state_changed().await;
                }
            }
            ShellHelperEvent::WorkerStarted { worker_gen } => {
                if self.vdhost_info().connected {
                    tracing::debug!(
                        worker_gen,
                        "ShellHelper worker started while VdHost connected; registering surface host"
                    );
                    if let Err(e) = self.ensure_surface_host_registered().await {
                        tracing::warn!(
                            worker_gen,
                            error = %e,
                            "register-surface-host after ShellHelper start failed"
                        );
                    }
                }
            }
        }
    }

    /// Wire `AndroidBridge`'s async stdout event channel into a background consumer task.
    pub fn spawn_shell_event_consumer(&self, cancel: CancellationToken) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        self.android.set_event_sender(Some(tx));
        let state = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    maybe_ev = rx.recv() => {
                        let Some(ev) = maybe_ev else { break; };
                        state.handle_shell_event(ev).await;
                    }
                }
            }
            state.android.set_event_sender(None);
        });
    }

    pub fn list_rules(&self) -> Vec<CaptureRule> {
        self.rules.read().clone()
    }

    /// Default-Deny notification rule evaluation.
    /// Layer 1 hard-denied packages, self packages (`io.local.vdhost`/`io.local.phonebridge`),
    /// and active kill-switch ALWAYS resolve to `Ignore`.
    pub fn evaluate_notification(&self, package: &str, title: &str, body: &str) -> MatchedRule {
        if self.kill_switch().capture_paused || safety::is_capture_denied_package(package) {
            return MatchedRule {
                action: RuleAction::Ignore,
                pseudonymize: true,
            };
        }
        let guard = self.rules.read();
        for rule in guard.iter() {
            if !rule.enabled || rule.package != package {
                continue;
            }
            if let Some(ref tre) = rule.title_regex {
                let tre = tre.trim();
                if !tre.is_empty() {
                    match Regex::new(tre) {
                        Ok(re) if re.is_match(title) => {}
                        _ => continue,
                    }
                }
            }
            if let Some(ref bre) = rule.body_regex {
                let bre = bre.trim();
                if !bre.is_empty() {
                    match Regex::new(bre) {
                        Ok(re) if re.is_match(body) => {}
                        _ => continue,
                    }
                }
            }
            return MatchedRule {
                action: rule.action,
                pseudonymize: rule.pseudonymize,
            };
        }
        MatchedRule {
            action: RuleAction::Ignore,
            pseudonymize: true,
        }
    }

    pub fn upsert_rule(&self, mut rule: CaptureRule) -> Result<CaptureRule> {
        rule.package = rule.package.trim().to_string();
        if rule.package.is_empty() {
            bail!("rule package must not be empty");
        }
        if safety::is_capture_denied_package(&rule.package) {
            bail!(
                "BLOCKED_SENSITIVE_CONTEXT: package '{}' is in immutable capture deny-list and cannot be captured",
                rule.package
            );
        }
        if let Some(ref tre) = rule.title_regex {
            let t = tre.trim();
            if !t.is_empty() {
                Regex::new(t).with_context(|| format!("invalid title_regex '{t}'"))?;
            }
        }
        if let Some(ref bre) = rule.body_regex {
            let b = bre.trim();
            if !b.is_empty() {
                Regex::new(b).with_context(|| format!("invalid body_regex '{b}'"))?;
            }
        }
        if rule.id.trim().is_empty() {
            let rnd = random_bytes::<6>()?;
            rule.id = format!("rule_{}", hex_encode(rnd.as_ref()));
        }

        let mut guard = self.rules.write();
        let mut candidate = RulesFile {
            rules: guard.clone(),
        };
        if let Some(existing) = candidate.rules.iter_mut().find(|r| r.id == rule.id) {
            *existing = rule.clone();
        } else {
            candidate.rules.push(rule.clone());
        }
        candidate.save(&self.paths.rules_path)?;
        *guard = candidate.rules;
        Ok(rule)
    }

    pub fn delete_rule(&self, rule_id: &str) -> Result<bool> {
        let mut guard = self.rules.write();
        let mut candidate = RulesFile {
            rules: guard.clone(),
        };
        candidate.rules.retain(|r| r.id != rule_id);
        if candidate.rules.len() == guard.len() {
            return Ok(false);
        }
        candidate.save(&self.paths.rules_path)?;
        *guard = candidate.rules;
        Ok(true)
    }

    pub async fn health_status(&self) -> HealthStatus {
        self.health_with_unread().await.0
    }

    // The Manager needs the global unread count, which the stats query already
    // computed. Keep it out of the shared health file and other peer responses.
    pub(crate) async fn health_with_unread(&self) -> (HealthStatus, u64) {
        let stats = self
            .store
            .stats()
            .await
            .unwrap_or(crate::storage::StorageStats {
                total_events: 0,
                unread_events: 0,
                latest_id: 0,
            });
        let ks = self.kill_switch();
        let bridge = self.bridge_info();
        let vdhost = self.vdhost_info();
        let rule_count = self.rules.read().len();
        #[cfg(unix)]
        let uid = unsafe { libc::getuid() };
        #[cfg(not(unix))]
        let uid = 0u32;

        let empty_fg = HashMap::new();
        let virtual_displays = self.virtual_displays_snapshot(&empty_fg);
        let first_vd = virtual_displays
            .first()
            .cloned()
            .unwrap_or_else(|| self.inactive_vd_info());

        let capture = self.capture.lock();
        let health = HealthStatus {
            capture_connected: capture.connected,
            listener_connected: capture.listener,
            daemon_ver: DAEMON_VERSION.to_string(),
            mode: self.mode,
            uid,
            started_at_ms: self.started_at_ms,
            updated_at_ms: now_epoch_ms(),
            bridge_connected: bridge.connected,
            vdhost_connected: vdhost.connected,
            bridge_flavor: bridge.flavor,
            bridge_uid: bridge.bridge_uid,
            capture_paused: ks.capture_paused,
            act_paused: ks.act_paused,
            allow_lockscreen_vd: ks.allow_lockscreen_vd,
            vd_bubble_enabled: ks.vd_bubble_enabled,
            event_count: stats.total_events,
            rule_count,
            listen_addr: self.config.listen_addr.clone(),
            pqc_kex: PQC_KEX_NAME.to_string(),
            pqc_sig: PQC_SIG_NAME.to_string(),
            virtual_display: Some(first_vd),
            virtual_displays,
        };
        (health, stats.unread_events)
    }

    pub async fn write_health_file(&self) -> Result<()> {
        let status = self.for_identity(None).health_status().await;
        let json = serde_json::to_vec_pretty(&status)?;
        write_secret_file(&self.paths.health_path, &json)
    }
}

pub fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn agent_vds_are_private_but_the_phone_manages_the_full_pool() {
        use rmcp::ServerHandler;
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let phone = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x66; 32]),
            vec![],
        )
        .unwrap();
        let alpha = phone.for_identity(Some("a1".repeat(48)));
        let beta = phone.for_identity(Some("beta".into()));
        assert_ne!(
            alpha.worker_vd_name("default").unwrap(),
            beta.worker_vd_name("default").unwrap()
        );
        for (id, state) in [(3, &alpha), (4, &beta)] {
            state
                .insert_vd_entry(ManagedVdEntry {
                    owner: state.identity_scope.clone(),
                    display_id: id,
                    name: "default".into(),
                    width: 600,
                    height: 960,
                    dpi: 280,
                    allow_lockscreen_vd: false,
                    foreground_pkg: Some(format!("app.{id}")),
                    app_label: None,
                    icon_sha256: None,
                    icon_png_b64: None,
                    input: Default::default(),
                    human_yield_until_ms: 0,
                    human_locked: false,
                    app_exited: false,
                    app_epoch: 0,
                    last_used_ms: now_epoch_ms(),
                    worker_gen: phone.android.worker_generation(),
                    created_seq: 0,
                })
                .unwrap();
        }
        assert_eq!(phone.active_vd_ids(), [3, 4]);
        assert_eq!(alpha.active_vd_ids(), [3]);
        assert_eq!(beta.active_vd_ids(), [4]);
        assert!(!alpha.can_access_display(0));
        assert!(!alpha.can_access_display(4));
        assert!(alpha.set_vd_human_lock(4, true).is_err());
        assert!(alpha.record_human_input(4).is_err());
        assert!(phone.set_vd_human_lock(4, true).is_ok());
        assert!(beta.check_vd_human_control(4).is_err());
        phone.request_desktop_preview(Some(4)).unwrap();
        assert_eq!(alpha.preview_open_state(), (0, None));
        let event = alpha.format_vd_events_json(&alpha.active_vds(), &HashMap::new(), true, false);
        assert!(!event.contains("app.3"));
        let mut clients = phone_mcp_core::config::AllowedClients::default();
        clients.add_pair(
            "alpha",
            &"ba".repeat(48),
            &"a1".repeat(48),
            Default::default(),
            None,
            None,
        );
        clients.save(&phone.paths.allowed_clients_path).unwrap();
        let event = alpha.format_vd_events_json(&alpha.active_vds(), &HashMap::new(), true, false);
        assert!(event.contains("app.3"));
        assert!(!event.contains("app.4"));
        let ro = crate::mcp_readonly::ReadonlyMcpServer::new(alpha.clone(), None);
        assert!(ro.get_tool("get_screen_tree").is_some());
        assert!(ro.get_tool("wait_for").is_some());
        assert!(ro.get_tool("query_notifications").is_none());
        assert!(ro.get_tool("list_shared_conversations").is_none());
        assert!(ro.get_tool("read_shared_messages").is_none());
        let act = crate::mcp_act::ActMcpServer::new(alpha.clone());
        assert!(act.get_tool("manage_virtual_display").is_some());
        assert!(act.get_tool("batch").is_some());
        assert!(act.get_tool("handoff").is_some());
        assert!(act.get_tool("manage_capture_rules").is_none());
        assert!(
            beta.destroy_vd_by_id(Some(3), true, VdCloseReason::ExplicitDestroy)
                .await
                .is_err()
        );
        assert_eq!(
            alpha
                .destroy_all_vds(true, VdCloseReason::ExplicitDestroy)
                .await
                .unwrap(),
            1
        );
        assert_eq!(phone.active_vd_ids(), [4]);
        assert!(alpha.recent_vd_tombstone(3).is_some());
        assert!(beta.recent_vd_tombstone(3).is_none());

        phone.set_vd_human_lock(4, false).unwrap();
        phone
            .handle_shell_event(ShellHelperEvent::VdTaskHandoff {
                display_id: 4,
                task_id: 22,
                new_display_id: 0,
            })
            .await;
        let (key, original) = beta.last_phone_handoff().unwrap();
        assert_eq!(key.display_id, 4);
        assert_eq!(original.owner, beta.identity_scope);
        assert!(alpha.last_phone_handoff().is_none());
        let snapshot = |state: &DaemonState| -> serde_json::Value {
            serde_json::from_str(&state.format_vd_events_json(&[], &HashMap::new(), true, false))
                .unwrap()
        };
        assert_eq!(snapshot(&beta)["phone_handoff"]["display_id"], 4);
        assert!(snapshot(&alpha)["phone_handoff"].is_null());
        assert!(snapshot(&phone)["phone_handoff"].is_null());
        assert!(
            alpha
                .reopen_handoff(key)
                .await
                .unwrap_err()
                .to_string()
                .contains("HANDOFF_EXPIRED")
        );
        let stale = VdHandoff {
            closed_at_ms: key.closed_at_ms - 1,
            ..key
        };
        assert!(
            beta.reopen_handoff(stale)
                .await
                .unwrap_err()
                .to_string()
                .contains("HANDOFF_EXPIRED")
        );
        phone.set_kill_switch(KillSwitch {
            act_paused: true,
            ..Default::default()
        });
        assert!(beta.last_phone_handoff().is_none());
        assert!(beta.reopen_handoff(key).await.is_err());
    }

    #[tokio::test]
    async fn rules_reject_hard_denied_and_3vd_pool_enforces_cap() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x33u8; 32]),
            vec![],
        )
        .unwrap();

        // Default KillSwitch: capture_paused=false, act_paused=false, allow_lockscreen_vd=false, vd_bubble_enabled=true
        let ks0 = state.kill_switch();
        assert!(!ks0.allow_lockscreen_vd);
        assert!(ks0.vd_bubble_enabled);

        // Default deny when no rules exist
        assert_eq!(
            state
                .evaluate_notification("com.tencent.mm", "群聊", "你好")
                .action,
            RuleAction::Ignore
        );

        // Hard-denied bank package and self-packages (vdhost / phonebridge) must be rejected on upsert
        for denied_pkg in [
            "com.chinamworld.bocmbci",
            "io.local.vdhost",
            "io.local.phonebridge",
        ] {
            let denied_rule = CaptureRule {
                id: "".into(),
                package: denied_pkg.into(),
                title_regex: None,
                body_regex: None,
                action: RuleAction::CaptureOnly,
                pseudonymize: true,
                enabled: true,
            };
            let err = state.upsert_rule(denied_rule).unwrap_err().to_string();
            assert!(
                err.contains("BLOCKED_SENSITIVE_CONTEXT"),
                "expected BLOCKED_SENSITIVE_CONTEXT for {denied_pkg}, got: {err}"
            );
        }

        // Valid WeChat group rule matches
        let ok_rule = state
            .upsert_rule(CaptureRule {
                id: "".into(),
                package: "com.tencent.mm".into(),
                title_regex: Some("技术群".into()),
                body_regex: None,
                action: RuleAction::CaptureAndDismiss,
                pseudonymize: true,
                enabled: true,
            })
            .unwrap();
        assert_eq!(
            state
                .evaluate_notification("com.tencent.mm", "AI 技术群", "开会")
                .action,
            RuleAction::CaptureAndDismiss
        );

        // Kill-switch overrides matched rule
        state.set_kill_switch(KillSwitch {
            capture_paused: true,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        assert_eq!(
            state
                .evaluate_notification("com.tencent.mm", "AI 技术群", "开会")
                .action,
            RuleAction::Ignore
        );
        assert!(state.delete_rule(&ok_rule.id).unwrap());

        // 3-VD pool tracking + MAX_VIRTUAL_DISPLAYS_REACHED enforcement
        let wgen = state.android.worker_generation();
        for (idx, (did, name)) in [(3, "qq"), (4, "bili"), (5, "settings")]
            .into_iter()
            .enumerate()
        {
            state
                .insert_vd_entry(ManagedVdEntry {
                    owner: None,
                    display_id: did,
                    name: name.into(),
                    width: 1080,
                    height: 2340,
                    dpi: 440,
                    allow_lockscreen_vd: false,
                    foreground_pkg: None,
                    app_label: None,
                    icon_sha256: None,
                    icon_png_b64: None,
                    input: Default::default(),
                    human_yield_until_ms: 0,
                    human_locked: false,
                    app_exited: false,
                    app_epoch: 0,
                    last_used_ms: now_epoch_ms() - (idx as i64) * 1000,
                    worker_gen: wgen,
                    created_seq: 0,
                })
                .unwrap();
        }
        assert_eq!(state.active_vd_ids(), vec![3, 4, 5]);

        // Per-VD 5s human-priority yield & lock isolation
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "snap_vd3".into(),
            1000,
            3,
            "com.tencent.mobileqq".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "snap_vd4".into(),
            1000,
            4,
            "tv.danmaku.bili".into(),
            1080,
            2340,
            vec![],
        ));
        // First human input transitions into 5s yield and clears ONLY VD 3 snapshots
        assert!(state.record_human_input(3).unwrap());
        // Second input (e.g. ACTION_MOVE) refreshes timer without re-triggering transition
        assert!(!state.record_human_input(3).unwrap());
        assert!(state.snapshots.latest_for_display(3).is_none());
        assert!(state.snapshots.latest_for_display(4).is_some());
        let yield_err = state.check_vd_human_control(3).unwrap_err().to_string();
        assert!(
            yield_err.contains("HUMAN_ACTIVE_YIELD")
                && yield_err.contains("retry_after_ms=")
                && yield_err.contains("get_screen_tree"),
            "got: {yield_err}"
        );
        assert!(state.check_vd_human_control(4).is_ok());
        // Releasing human yield immediately restores AI control on VD 3
        assert!(state.release_human_yield(3).unwrap());
        assert!(state.check_vd_human_control(3).is_ok());

        // Per-VD human lock blocks ONLY VD 4, leaving VD 3 & VD 5 unaffected
        assert!(state.set_vd_human_lock(4, true).unwrap());
        assert!(state.snapshots.latest_for_display(4).is_none());
        let lock_err = state.check_vd_human_control(4).unwrap_err().to_string();
        assert!(lock_err.contains("VD_HUMAN_LOCKED"), "got: {lock_err}");
        // Attempting to resize-recreate locked VD "bili" MUST be rejected with VD_HUMAN_LOCKED!
        let resize_err = state
            .create_or_get_vd(Some("bili"), Some(720), Some(1560), Some(320))
            .await
            .unwrap_err()
            .to_string();
        assert!(resize_err.contains("VD_HUMAN_LOCKED"), "got: {resize_err}");
        assert!(state.check_vd_human_control(3).is_ok());
        assert!(state.check_vd_human_control(5).is_ok());
        assert!(state.set_vd_human_lock(4, false).unwrap());
        assert!(state.check_vd_human_control(4).is_ok());

        // 4th distinct VD MUST fail with MAX_VIRTUAL_DISPLAYS_REACHED
        let err = state
            .create_or_get_vd(Some("fourth"), Some(1080), Some(2340), Some(440))
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("MAX_VIRTUAL_DISPLAYS_REACHED"), "got: {err}");

        // Destroying without display_id when >1 active MUST ask for display_id or destroy_all
        let err_multi = state
            .destroy_vd_by_id(None, true, VdCloseReason::ExplicitDestroy)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err_multi.contains("MULTIPLE_VIRTUAL_DISPLAYS_ACTIVE"),
            "got: {err_multi}"
        );

        // Effective lockscreen guard stays false for a non-lockscreen VD even if KillSwitch flips
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        assert!(!state.effective_vd_allow_lockscreen(3));
        state.set_kill_switch(KillSwitch::default());

        // HealthStatus exposes all 3 VDs + first VD backward compat
        let h1 = state.health_status().await;
        assert_eq!(h1.virtual_displays.len(), 3);
        assert_eq!(
            h1.virtual_display.as_ref().and_then(|v| v.display_id),
            Some(3)
        );
        assert!(h1.vd_bubble_enabled);

        // Phase 3D async ShellHelperEvent handling:
        // 1. VdResized updates dimensions & invalidates ONLY that VD's snapshots
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s_resize_4".into(),
            1000,
            4,
            "tv.danmaku.bili".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s_resize_5".into(),
            1000,
            5,
            "com.android.settings".into(),
            1080,
            2340,
            vec![],
        ));
        state
            .handle_shell_event(ShellHelperEvent::VdResized {
                display_id: 4,
                width: 992,
                height: 1748,
                dpi: 440,
            })
            .await;
        let vd4_resized = state.active_vd(4).unwrap();
        assert_eq!(
            (vd4_resized.width, vd4_resized.height, vd4_resized.dpi),
            (992, 1748, 440)
        );
        assert!(state.snapshots.latest_for_display(4).is_none());
        assert!(state.snapshots.latest_for_display(5).is_some());

        // Idempotent create_or_get_vd(Some("bili"), None, None, None) after Bubble vd_resized
        // MUST preserve live resized dimensions (992x1748@440) instead of recreating as 1080x2340@440!
        assert_eq!(
            resolve_vd_create_dims(None, None, None, None),
            (DEFAULT_VD_WIDTH, DEFAULT_VD_HEIGHT, DEFAULT_VD_DPI)
        );
        assert_eq!(
            resolve_vd_create_dims(Some(&vd4_resized), None, None, None),
            (992, 1748, 440)
        );
        assert_eq!(
            resolve_vd_create_dims(Some(&vd4_resized), Some(720), None, None),
            (720, 1748, 440)
        );
        // Even while VD 4 is human_locked, omitted-dimension create_or_get_vd does NOT trigger
        // resize-recreate (so it doesn't fail with VD_HUMAN_LOCKED, whereas explicit new dims do!)
        state.set_vd_human_lock(4, true).unwrap();
        let explicit_resize_err = state
            .create_or_get_vd(Some("bili"), Some(1080), Some(2340), Some(440))
            .await
            .unwrap_err()
            .to_string();
        assert!(
            explicit_resize_err.contains("VD_HUMAN_LOCKED"),
            "explicit dim change on locked resized VD must fail with VD_HUMAN_LOCKED, got: {explicit_resize_err}"
        );
        let omitted_dim_res = state.create_or_get_vd(Some("bili"), None, None, None).await;
        if let Err(e) = omitted_dim_res {
            assert!(
                !e.to_string().contains("VD_HUMAN_LOCKED"),
                "omitted-dim create after Bubble resize must preserve (992,1748,440) and not recreate: {e}"
            );
        }
        state.set_vd_human_lock(4, false).unwrap();

        // 2. VdHumanInput triggers 5s yield & clears snapshots for target VD
        state
            .handle_shell_event(ShellHelperEvent::VdHumanInput { display_id: 5 })
            .await;
        assert!(state.snapshots.latest_for_display(5).is_none());
        assert!(
            state
                .check_vd_human_control(5)
                .unwrap_err()
                .to_string()
                .contains("HUMAN_ACTIVE_YIELD")
        );
        state.release_human_yield(5).unwrap();

        // 3. VdTaskHandoff (new_display_id == 0) tears down VD with remove_task=false & records HandedOffToUser tombstone!
        {
            let mut guard = state.vds.write();
            if let Some(v4) = guard.get_mut(&4) {
                v4.foreground_pkg = Some("tv.danmaku.bili".into());
            }
        }
        *state.test_destroy_log.lock() = Some(Vec::new());
        state
            .handle_shell_event(ShellHelperEvent::VdTaskHandoff {
                display_id: 4,
                task_id: 1784,
                new_display_id: 0,
            })
            .await;
        assert!(!state.is_active_vd(4));
        assert_eq!(state.active_vd_ids(), vec![3, 5]);
        assert_eq!(*state.test_destroy_log.lock(), Some(vec![(Some(4), false)]));
        let handoff_err = state.format_inactive_vd_error(4);
        assert!(
            handoff_err.contains("VD_HANDED_OFF_TO_USER")
                && handoff_err.contains("'bili'")
                && handoff_err.contains("pkg='tv.danmaku.bili'"),
            "got: {handoff_err}"
        );

        // 4. WorkerStarted while VdHost connected triggers register-surface-host & deduplicates
        *state.test_register_surface_calls.lock() = Some(Vec::new());
        state.set_peer_connected(
            PeerRole::VdHost,
            BridgeConnInfo {
                connected: true,
                flavor: Some("root".into()),
                bridge_uid: Some(10235),
                app_ver: Some("0.1.0".into()),
            },
        );
        state
            .handle_shell_event(ShellHelperEvent::WorkerStarted { worker_gen: 1 })
            .await;
        state
            .handle_shell_event(ShellHelperEvent::WorkerStarted { worker_gen: 1 })
            .await;
        assert_eq!(
            state
                .test_register_surface_calls
                .lock()
                .as_ref()
                .unwrap()
                .len(),
            1
        );

        // 5. Idle reaper destroys expired VD with remove_task=true & records IdleExpired tombstone,
        //    then destroy_all(true, ClosedByPause) records ClosedByPause tombstone.
        {
            let mut guard = state.vds.write();
            if let Some(v3) = guard.get_mut(&3) {
                v3.last_used_ms = now_epoch_ms() - ((VD_IDLE_TIMEOUT_SECS as i64) + 5) * 1_000;
            }
        }
        assert_eq!(state.reap_idle_vds().await, 1);
        assert_eq!(state.active_vd_ids(), vec![5]);
        let idle_err = state.format_inactive_vd_error(3);
        assert!(
            idle_err.contains("VD_IDLE_EXPIRED")
                && idle_err.contains("600s")
                && idle_err.contains("'qq'"),
            "got: {idle_err}"
        );
        assert_eq!(
            state
                .destroy_all_vds(true, VdCloseReason::ClosedByPause)
                .await
                .unwrap(),
            1
        );
        assert!(state.active_vd_ids().is_empty());
        let pause_err = state.format_inactive_vd_error(5);
        assert!(
            pause_err.contains("VD_CLOSED_BY_PAUSE") && pause_err.contains("'settings'"),
            "got: {pause_err}"
        );
        assert_eq!(
            *state.test_destroy_log.lock(),
            Some(vec![(Some(4), false), (Some(3), true), (None, true)])
        );

        state.store.shutdown();
    }

    #[tokio::test]
    async fn vd_tombstones_cover_all_reasons_and_bound_at_ten_entries() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x34u8; 32]),
            vec![],
        )
        .unwrap();
        let wgen = state.android.worker_generation();

        let mk = |did: u32, name: &str, pkg: Option<&str>| ManagedVdEntry {
            owner: None,
            display_id: did,
            name: name.into(),
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd: false,
            foreground_pkg: pkg.map(Into::into),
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
        };

        // 1. Unknown display_id (never existed)
        let unknown_err = state.format_inactive_vd_error(99);
        assert!(
            unknown_err.starts_with("INVALID_DISPLAY_ID:")
                && !unknown_err.contains("previously destroyed"),
            "got: {unknown_err}"
        );

        // 2. All VdCloseReason variants produce exact structured error prefixes
        let cases = [
            (
                10,
                "idle_vd",
                None,
                VdCloseReason::IdleExpired,
                "VD_IDLE_EXPIRED:",
            ),
            (
                11,
                "handoff_vd",
                Some("com.tencent.mm"),
                VdCloseReason::HandedOffToUser,
                "VD_HANDED_OFF_TO_USER:",
            ),
            (
                12,
                "bubble_vd",
                Some("tv.danmaku.bili"),
                VdCloseReason::DismissedByUser,
                "VD_DISMISSED_BY_USER:",
            ),
            (
                13,
                "pause_vd",
                None,
                VdCloseReason::ClosedByPause,
                "VD_CLOSED_BY_PAUSE:",
            ),
            (
                15,
                "policy_vd",
                None,
                VdCloseReason::LockscreenPolicyChanged,
                "VD_POLICY_CHANGED:",
            ),
            (
                14,
                "explicit_vd",
                None,
                VdCloseReason::ExplicitDestroy,
                "INVALID_DISPLAY_ID:",
            ),
        ];
        for (did, name, pkg, reason, expected_prefix) in cases {
            state.insert_vd_entry(mk(did, name, pkg)).unwrap();
            let (destroyed, _) = state
                .destroy_vd_by_id(Some(did), true, reason)
                .await
                .unwrap();
            assert!(destroyed);
            let tomb = state.recent_vd_tombstone(did).unwrap();
            assert_eq!(tomb.reason, reason);
            assert!(tomb.closed_at_ms > 0);
            let msg = state.format_inactive_vd_error(did);
            assert!(
                msg.starts_with(expected_prefix),
                "expected {expected_prefix}, got: {msg}"
            );
            assert!(msg.contains(name), "expected name '{name}' in: {msg}");
        }
        assert!(
            state
                .format_inactive_vd_error(11)
                .contains("pkg='com.tencent.mm'")
        );
        assert!(
            state
                .format_inactive_vd_error(12)
                .contains("do NOT silently reopen without asking")
        );
        assert!(
            state
                .format_inactive_vd_error(14)
                .contains("was previously destroyed")
        );

        // 3. Reusing a display_id clears its stale tombstone
        state.insert_vd_entry(mk(12, "reused", None)).unwrap();
        assert!(state.recent_vd_tombstone(12).is_none());
        let _ = state
            .destroy_vd_by_id(Some(12), true, VdCloseReason::ExplicitDestroy)
            .await
            .unwrap();
        assert_eq!(
            state.recent_vd_tombstone(12).unwrap().reason,
            VdCloseReason::ExplicitDestroy
        );

        // 4. Bounded ring buffer retains only the last MAX_VD_TOMBSTONES (10) destroyed VDs
        for did in 100u32..112u32 {
            state
                .insert_vd_entry(mk(did, &format!("vd_{did}"), None))
                .unwrap();
            let _ = state
                .destroy_vd_by_id(Some(did), true, VdCloseReason::DismissedByUser)
                .await
                .unwrap();
        }
        // 100 and 101 were evicted; 102..111 (10 entries) remain
        assert!(state.recent_vd_tombstone(100).is_none());
        assert!(state.recent_vd_tombstone(101).is_none());
        assert!(
            state
                .format_inactive_vd_error(100)
                .starts_with("INVALID_DISPLAY_ID:")
        );
        for did in 102u32..112u32 {
            assert_eq!(
                state.recent_vd_tombstone(did).unwrap().reason,
                VdCloseReason::DismissedByUser
            );
            assert!(
                state
                    .format_inactive_vd_error(did)
                    .starts_with("VD_DISMISSED_BY_USER:")
            );
        }

        state.store.shutdown();
    }

    #[tokio::test]
    async fn vd_app_ready_wakes_waiter_clears_snapshots_and_handles_timeout_or_destroy() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x35u8; 32]),
            vec![],
        )
        .unwrap();
        let wgen = state.android.worker_generation();

        state
            .insert_vd_entry(ManagedVdEntry {
                owner: None,
                display_id: 84,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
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
            })
            .unwrap();
        state
            .insert_vd_entry(ManagedVdEntry {
                owner: None,
                display_id: 85,
                name: "other".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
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
            })
            .unwrap();
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s84".into(),
            1000,
            84,
            "com.old.pkg".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s85".into(),
            1000,
            85,
            "com.android.settings".into(),
            1080,
            2340,
            vec![],
        ));

        // 1. Concurrent VdAppReady wakes waiter well before 1500ms timeout (ignores intermediate pkg first)
        let st_bg = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            st_bg
                .handle_shell_event(ShellHelperEvent::VdAppReady {
                    display_id: 84,
                    package: "com.android.launcher3".into(),
                })
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            st_bg
                .handle_shell_event(ShellHelperEvent::VdAppReady {
                    display_id: 84,
                    package: "tv.danmaku.bili".into(),
                })
                .await;
        });
        let started = tokio::time::Instant::now();
        assert!(
            state
                .wait_for_vd_app_ready(84, "tv.danmaku.bili", Duration::from_millis(1500))
                .await
        );
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(
            state.active_vd(84).unwrap().foreground_pkg.as_deref(),
            Some("tv.danmaku.bili")
        );
        // Cleared ONLY VD 84 snapshots, preserved sibling VD 85 snapshots!
        assert!(state.snapshots.latest_for_display(84).is_none());
        assert!(state.snapshots.latest_for_display(85).is_some());

        // 2. Already-ready package returns immediately without waiting (zero lost-wakeup)
        let t0 = tokio::time::Instant::now();
        assert!(
            state
                .wait_for_vd_app_ready(84, "tv.danmaku.bili", Duration::from_millis(1500))
                .await
        );
        assert!(t0.elapsed() < Duration::from_millis(50));

        // 2b. VdAppExited sets app_exited=true, and wait_for_vd_app_ready waits for same-pkg VdAppReady
        //     to reset app_exited=false instead of returning prematurely!
        //     Also verify stale app_epoch blocks a delayed post-Back mark_vd_app_exited_if_epoch!
        let epoch_before_relaunch = state.vd_app_epoch(84).unwrap();
        state
            .handle_shell_event(ShellHelperEvent::VdAppExited { display_id: 84 })
            .await;
        assert!(state.active_vd(84).unwrap().app_exited);
        let st_relaunch = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            st_relaunch
                .handle_shell_event(ShellHelperEvent::VdAppReady {
                    display_id: 84,
                    package: "tv.danmaku.bili".into(),
                })
                .await;
        });
        assert!(
            state
                .wait_for_vd_app_ready(84, "tv.danmaku.bili", Duration::from_millis(1500))
                .await
        );
        assert!(!state.active_vd(84).unwrap().app_exited);
        let epoch_after_relaunch = state.vd_app_epoch(84).unwrap();
        assert_ne!(epoch_after_relaunch, epoch_before_relaunch);
        // Stale post-Back timer carrying pre-relaunch epoch MUST be ignored!
        assert!(!state.mark_vd_app_exited_if_epoch(84, epoch_before_relaunch));
        assert!(!state.active_vd(84).unwrap().app_exited);
        // Matching current epoch succeeds cleanly
        assert!(state.mark_vd_app_exited_if_epoch(84, epoch_after_relaunch));
        assert!(state.active_vd(84).unwrap().app_exited);
        // Reset back for subsequent checks
        state
            .handle_shell_event(ShellHelperEvent::VdAppReady {
                display_id: 84,
                package: "tv.danmaku.bili".into(),
            })
            .await;
        assert!(!state.active_vd(84).unwrap().app_exited);

        // 3. Tracked VD conflict check detects conflict on other VD, ignores excluded VD
        assert!(
            state
                .check_tracked_vd_app_conflict("tv.danmaku.bili", Some(84))
                .is_ok()
        );
        let conf = state
            .check_tracked_vd_app_conflict("tv.danmaku.bili", Some(85))
            .unwrap_err()
            .to_string();
        assert!(conf.contains("VD_APP_CONFLICT"), "got: {conf}");

        // 4. Timeout returns false gracefully
        assert!(
            !state
                .wait_for_vd_app_ready(84, "com.never.arrives", Duration::from_millis(40))
                .await
        );

        // 5. Destroying VD while waiter is parked wakes it immediately with false
        let st_destroy = state.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let _ = st_destroy
                .destroy_vd_by_id(Some(84), true, VdCloseReason::DismissedByUser)
                .await;
        });
        let t1 = tokio::time::Instant::now();
        assert!(
            !state
                .wait_for_vd_app_ready(84, "com.still.loading", Duration::from_millis(1500))
                .await
        );
        assert!(t1.elapsed() < Duration::from_millis(500));

        state.store.shutdown();
    }

    #[tokio::test]
    async fn gate_cache_fast_path_and_instant_invalidation_plus_desktop_preview_seq() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x36u8; 32]),
            vec![],
        )
        .unwrap();
        let wgen = state.android.worker_generation();

        // No active VDs -> request_desktop_preview rejects cleanly
        assert!(
            state
                .request_desktop_preview(None)
                .unwrap_err()
                .to_string()
                .contains("NO_ACTIVE_VIRTUAL_DISPLAY")
        );

        state
            .insert_vd_entry(ManagedVdEntry {
                owner: None,
                display_id: 84,
                name: "settings".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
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
            })
            .unwrap();

        // 1. Gate cache fast-path & instant invalidation on act_paused, foreground_pkg change, and destroy_vd
        assert!(!state.is_recent_vd_gate_ok(84));
        state.record_vd_gate_ok(84);
        assert!(state.is_recent_vd_gate_ok(84));

        let before = state.active_vd(84).unwrap();
        let permit = state.act_permit().unwrap();
        let (replaced, _, _) = state.register_vd_stream(84);
        let (current, _, _) = state.register_vd_stream(84);
        assert!(
            state
                .publish_gate_check(&before, Some(replaced), &permit)
                .is_err()
        );
        assert!(
            state
                .publish_gate_check(&before, Some(current), &permit)
                .is_ok()
        );

        // set_kill_switch invalidates cache immediately
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        assert!(!state.is_recent_vd_gate_ok(84));
        assert!(state.publish_gate_check(&before, None, &permit).is_err());
        // act_paused blocks request_desktop_preview
        assert!(
            state
                .request_desktop_preview(Some(84))
                .unwrap_err()
                .to_string()
                .contains("ACT_PAUSED_BY_USER")
        );

        state.set_kill_switch(KillSwitch::default());
        state.record_vd_gate_ok(84);
        assert!(state.is_recent_vd_gate_ok(84));

        // foreground_pkg change via refresh_vd_app_metadata invalidates cache immediately
        assert!(state.refresh_vd_app_metadata(84, "tv.danmaku.bili").await);
        assert!(!state.is_recent_vd_gate_ok(84));

        let permit = state.act_permit().unwrap();
        assert!(state.publish_gate_check(&before, None, &permit).is_err());
        assert!(!state.is_recent_vd_gate_ok(84));

        // foreground_pkg change via VdAppReady invalidates cache immediately
        state.record_vd_gate_ok(84);
        assert!(state.is_recent_vd_gate_ok(84));
        state
            .handle_shell_event(ShellHelperEvent::VdAppReady {
                display_id: 84,
                package: "com.android.settings".into(),
            })
            .await;
        assert!(!state.is_recent_vd_gate_ok(84));

        // 2. request_desktop_preview bumps preview_open_seq monotonically and validates display_id
        assert_eq!(state.preview_open_state(), (0, None));
        assert!(state.request_desktop_preview(Some(0)).is_err());
        assert!(state.request_desktop_preview(Some(999)).is_err());
        assert_eq!(
            state.request_desktop_preview(Some(84)).unwrap(),
            (1, Some(84))
        );
        assert_eq!(state.preview_open_state(), (1, Some(84)));
        assert_eq!(state.request_desktop_preview(None).unwrap(), (2, Some(84)));
        assert_eq!(state.preview_open_state(), (2, Some(84)));

        // destroy_vd invalidates gate cache and clears preview_focus_display_id while keeping seq monotonic
        state.record_vd_gate_ok(84);
        assert!(state.is_recent_vd_gate_ok(84));
        let _ = state
            .destroy_vd_by_id(Some(84), true, VdCloseReason::ExplicitDestroy)
            .await
            .unwrap();
        assert!(!state.is_recent_vd_gate_ok(84));
        assert_eq!(state.preview_open_state(), (2, None));

        state.store.shutdown();
    }
}
