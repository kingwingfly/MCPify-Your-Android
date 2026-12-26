use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::config::{DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::ipc::IpcMessage;
use phone_mcp_core::pqc::{
    PQC_KEX_NAME, PQC_SIG_NAME, hex_encode, hkdf_sha384_aes256_key, random_bytes,
    write_secret_file,
};
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    CaptureRule, HealthStatus, KillSwitch, PeerRole, RuleAction, RuntimeMode, VirtualDisplayInfo,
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
    stream_id: u64,
    cancel: CancellationToken,
    stop_reason: Arc<StdMutex<Option<StreamStopReason>>>,
}

/// Exact teardown cause recorded in the bounded recent-VD tombstone ring buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VdCloseReason {
    IdleExpired,
    HandedOffToUser,
    DismissedByUser,
    ClosedByPause,
    ExplicitDestroy,
}

/// Tombstone describing why a recently destroyed managed VirtualDisplay is no longer active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VdTombstone {
    pub display_id: u32,
    pub name: String,
    pub foreground_pkg: Option<String>,
    pub reason: VdCloseReason,
    #[allow(dead_code)]
    pub closed_at_ms: i64,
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

#[derive(Debug, Clone)]
pub struct ManagedVdEntry {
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

#[derive(Debug, Clone)]
pub struct MatchedRule {
    pub action: RuleAction,
    pub pseudonymize: bool,
}

#[derive(Clone)]
pub struct DaemonState {
    pub mode: RuntimeMode,
    pub paths: ModePaths,
    pub config: DaemonConfig,
    pub anon_key: Zeroizing<[u8; 32]>,
    pub store: EventStore,
    pub android: AndroidBridge,
    pub snapshots: SnapshotCache,
    pub rules: Arc<RwLock<Vec<CaptureRule>>>,
    pub kill_switch: Arc<RwLock<KillSwitch>>,
    pub bridge: Arc<RwLock<BridgeConnInfo>>,
    pub vdhost: Arc<RwLock<BridgeConnInfo>>,
    pub vds: Arc<RwLock<HashMap<u32, ManagedVdEntry>>>,
    vd_tombstones: Arc<RwLock<VecDeque<VdTombstone>>>,
    icon_cache: Arc<RwLock<HashMap<String, CachedAppIcon>>>,
    vd_seq: Arc<AtomicU64>,
    surface_host_registered_gen: Arc<AtomicU64>,
    surface_host_reg_lock: Arc<AsyncMutex<()>>,
    bridge_push_tx: Arc<RwLock<Option<UnboundedSender<IpcMessage>>>>,
    vdhost_push_tx: Arc<RwLock<Option<UnboundedSender<IpcMessage>>>>,
    vdhost_sent_icons: Arc<StdMutex<HashSet<String>>>,
    act_mcp_peers: Arc<StdMutex<Vec<(u64, Peer<RoleServer>)>>>,
    act_peer_seq: Arc<AtomicU64>,
    vd_events_tx: broadcast::Sender<String>,
    active_vd_streams: Arc<StdMutex<HashMap<u32, ActiveVdStream>>>,
    stream_seq: Arc<AtomicU64>,
    vd_move_gate_ok_ms: Arc<StdMutex<HashMap<u32, i64>>>,
    preview_open_seq: Arc<AtomicU64>,
    preview_focus_display_id: Arc<RwLock<Option<u32>>>,
    pub vdhost_wake_notify: Arc<Notify>,
    pub vd_ready_notify: Arc<Notify>,
    pub started_at_ms: i64,
    #[cfg(test)]
    pub test_vd_input_log: Arc<StdMutex<Option<Vec<(u32, String)>>>>,
    #[cfg(test)]
    pub test_destroy_log: Arc<StdMutex<Option<Vec<(Option<u32>, bool)>>>>,
    #[cfg(test)]
    pub test_register_surface_calls: Arc<StdMutex<Option<Vec<u64>>>>,
    #[cfg(test)]
    pub test_window_states: Arc<StdMutex<Option<HashMap<u32, gate::DeviceWindowState>>>>,
    #[cfg(test)]
    pub test_stream_pipes: Arc<
        StdMutex<
            Option<
                HashMap<u32, VecDeque<(tokio::io::DuplexStream, crate::android::ShellVdStreamInfo)>>,
            >,
        >,
    >,
    #[cfg(test)]
    pub test_stream_stop_log: Arc<StdMutex<Option<Vec<u32>>>>,
    #[cfg(test)]
    pub test_relaunch_log: Arc<StdMutex<Option<Vec<(u32, String)>>>>,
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
    pub fn new(
        mode: RuntimeMode,
        paths: ModePaths,
        config: DaemonConfig,
        master_key: Zeroizing<[u8; 32]>,
        rules: Vec<CaptureRule>,
    ) -> Result<Self> {
        let now_ms = now_epoch_ms();
        let retention_ms = i64::from(config.retention_days.max(1)) * 86_400_000;
        let initial_cutoff = now_ms.saturating_sub(retention_ms);

        let anon_key = hkdf_sha384_aes256_key(
            master_key.as_ref(),
            b"phone-mcp-anon-v1",
            b"phone-mcp:v1:pseudonym-key",
        )?;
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
            mode,
            paths,
            config,
            anon_key,
            store,
            android,
            snapshots: SnapshotCache::default(),
            rules: Arc::new(RwLock::new(clean_rules)),
            kill_switch: Arc::new(RwLock::new(KillSwitch::default())),
            bridge: Arc::new(RwLock::new(BridgeConnInfo::default())),
            vdhost: Arc::new(RwLock::new(BridgeConnInfo::default())),
            vds: Arc::new(RwLock::new(HashMap::new())),
            vd_tombstones: Arc::new(RwLock::new(VecDeque::with_capacity(MAX_VD_TOMBSTONES))),
            icon_cache: Arc::new(RwLock::new(HashMap::new())),
            vd_seq: Arc::new(AtomicU64::new(1)),
            surface_host_registered_gen: Arc::new(AtomicU64::new(0)),
            surface_host_reg_lock: Arc::new(AsyncMutex::new(())),
            bridge_push_tx: Arc::new(RwLock::new(None)),
            vdhost_push_tx: Arc::new(RwLock::new(None)),
            vdhost_sent_icons: Arc::new(StdMutex::new(HashSet::new())),
            act_mcp_peers: Arc::new(StdMutex::new(Vec::new())),
            act_peer_seq: Arc::new(AtomicU64::new(1)),
            vd_events_tx,
            active_vd_streams: Arc::new(StdMutex::new(HashMap::new())),
            stream_seq: Arc::new(AtomicU64::new(1)),
            vd_move_gate_ok_ms: Arc::new(StdMutex::new(HashMap::new())),
            preview_open_seq: Arc::new(AtomicU64::new(0)),
            preview_focus_display_id: Arc::new(RwLock::new(None)),
            vdhost_wake_notify: Arc::new(Notify::new()),
            vd_ready_notify: Arc::new(Notify::new()),
            started_at_ms: now_ms,
            #[cfg(test)]
            test_vd_input_log: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_destroy_log: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_register_surface_calls: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_window_states: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_stream_pipes: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_stream_stop_log: Arc::new(StdMutex::new(None)),
            #[cfg(test)]
            test_relaunch_log: Arc::new(StdMutex::new(None)),
        })
    }

    pub fn kill_switch(&self) -> KillSwitch {
        *self.kill_switch.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_kill_switch(&self, ks: KillSwitch) {
        *self.kill_switch.write().unwrap_or_else(|e| e.into_inner()) = ks;
        self.clear_vd_gate_cache(None);
        if ks.act_paused {
            self.cancel_all_vd_streams(StreamStopReason::SensitiveOrPaused);
        }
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
            .unwrap_or_else(|e| e.into_inner())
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
        serde_json::json!({
            "active_displays": active_displays,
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
        let focus = *self
            .preview_focus_display_id
            .read()
            .unwrap_or_else(|e| e.into_inner());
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
        *self
            .preview_focus_display_id
            .write()
            .unwrap_or_else(|e| e.into_inner()) = focus_id;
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
    ) -> (u64, CancellationToken, Arc<StdMutex<Option<StreamStopReason>>>) {
        let stream_id = self.stream_seq.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();
        let stop_reason = Arc::new(StdMutex::new(None));
        let prev = {
            let mut guard = self
                .active_vd_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.insert(
                display_id,
                ActiveVdStream {
                    stream_id,
                    cancel: cancel.clone(),
                    stop_reason: stop_reason.clone(),
                },
            )
        };
        if let Some(old) = prev {
            *old.stop_reason.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(StreamStopReason::Replaced);
            old.cancel.cancel();
        }
        (stream_id, cancel, stop_reason)
    }

    /// Cancel the active `PMV1` stream on `display_id` (if any) with explicit `reason`.
    pub fn cancel_vd_stream(&self, display_id: u32, reason: StreamStopReason) {
        let active = self
            .active_vd_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&display_id)
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()));
        if let Some((cancel, slot)) = active {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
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
            .unwrap_or_else(|e| e.into_inner())
            .get(&display_id)
            .filter(|s| s.stream_id == stream_id)
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()));
        if let Some((cancel, slot)) = active {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if guard.is_none() {
                *guard = Some(reason);
            }
            drop(guard);
            cancel.cancel();
        }
    }

    /// Cancel ALL active `PMV1` streams cleanly (e.g. on `act_paused=true`, `destroy_all_vds`, or shutdown).
    pub fn cancel_all_vd_streams(&self, reason: StreamStopReason) {
        let active: Vec<(CancellationToken, Arc<StdMutex<Option<StreamStopReason>>>)> = self
            .active_vd_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .map(|s| (s.cancel.clone(), s.stop_reason.clone()))
            .collect();
        for (cancel, slot) in active {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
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
        let mut guard = self
            .active_vd_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if guard.get(&display_id).is_some_and(|s| s.stream_id == stream_id) {
            guard.remove(&display_id);
            true
        } else {
            false
        }
    }

    pub fn is_recent_vd_gate_ok(&self, display_id: u32) -> bool {
        #[cfg(test)]
        if self
            .test_window_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
        {
            return false;
        }
        let guard = self
            .vd_move_gate_ok_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard
            .get(&display_id)
            .is_some_and(|&ts| now_epoch_ms().saturating_sub(ts) <= VD_GATE_CACHE_TTL_MS)
    }

    pub fn record_vd_gate_ok(&self, display_id: u32) {
        self.vd_move_gate_ok_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(display_id, now_epoch_ms());
    }

    pub fn clear_vd_gate_cache(&self, display_id: Option<u32>) {
        let mut guard = self
            .vd_move_gate_ok_ms
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
                *self.bridge.write().unwrap_or_else(|e| e.into_inner()) = info;
            }
            PeerRole::VdHost => {
                // Reset surface-host registration generation on every VdHost connect/disconnect
                // so a newly connected VdHost session always receives the live IVdSurface IBinder.
                self.surface_host_registered_gen.store(0, Ordering::Release);
                *self.vdhost.write().unwrap_or_else(|e| e.into_inner()) = info;
            }
        }
    }

    pub fn bridge_info(&self) -> BridgeConnInfo {
        self.bridge.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn vdhost_info(&self) -> BridgeConnInfo {
        self.vdhost.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_peer_push_tx(&self, role: PeerRole, tx: Option<UnboundedSender<IpcMessage>>) {
        match role {
            PeerRole::Bridge => {
                *self.bridge_push_tx.write().unwrap_or_else(|e| e.into_inner()) = tx;
            }
            PeerRole::VdHost => {
                // Reset per-connection icon dedup table whenever VdHost connects or disconnects
                // so a fresh VdHost connection immediately receives all active VD icons.
                let mut sent = self
                    .vdhost_sent_icons
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                sent.clear();
                *self.vdhost_push_tx.write().unwrap_or_else(|e| e.into_inner()) = tx;
            }
        }
    }

    /// Return all live managed VirtualDisplays in deterministic creation order,
    /// automatically pruning any stale entries from a restarted `ShellHelper` worker.
    pub fn active_vds(&self) -> Vec<ManagedVdEntry> {
        let cur_gen = self.android.worker_generation();
        let mut stale_ids = Vec::new();
        let mut entries: Vec<ManagedVdEntry> = {
            let guard = self.vds.read().unwrap_or_else(|e| e.into_inner());
            let mut list = Vec::with_capacity(guard.len());
            for entry in guard.values() {
                if entry.worker_gen != cur_gen {
                    stale_ids.push(entry.display_id);
                } else {
                    list.push(entry.clone());
                }
            }
            list
        };
        if !stale_ids.is_empty() {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            for id in stale_ids {
                guard.remove(&id);
                self.snapshots.clear_display(id);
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
        self.active_vds().into_iter().map(|e| e.display_id).collect()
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
        let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
        let existing_same_name: Option<u32> = guard
            .values()
            .find(|v| v.name == entry.name)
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
        if let Some(old_id) = existing_same_name
            && old_id != entry.display_id
        {
            guard.remove(&old_id);
            self.snapshots.clear_display(old_id);
        }
        let new_id = entry.display_id;
        guard.insert(new_id, entry);
        drop(guard);
        // Clear any stale tombstone if Android reuses this display_id for a newly created VD.
        let mut tombs = self
            .vd_tombstones
            .write()
            .unwrap_or_else(|e| e.into_inner());
        tombs.retain(|t| t.display_id != new_id);
        Ok(())
    }

    fn record_vd_tombstone(&self, entry: &ManagedVdEntry, reason: VdCloseReason) {
        let mut tombs = self
            .vd_tombstones
            .write()
            .unwrap_or_else(|e| e.into_inner());
        tombs.retain(|t| t.display_id != entry.display_id);
        while tombs.len() >= MAX_VD_TOMBSTONES {
            tombs.pop_front();
        }
        tombs.push_back(VdTombstone {
            display_id: entry.display_id,
            name: entry.name.clone(),
            foreground_pkg: entry.foreground_pkg.clone(),
            reason,
            closed_at_ms: now_epoch_ms(),
        });
    }

    /// Look up the most recent tombstone recorded for `display_id` (bounded to last 10 destroyed VDs).
    pub fn recent_vd_tombstone(&self, display_id: u32) -> Option<VdTombstone> {
        let tombs = self
            .vd_tombstones
            .read()
            .unwrap_or_else(|e| e.into_inner());
        tombs.iter().rev().find(|t| t.display_id == display_id).cloned()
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
                    "VD_CLOSED_BY_PAUSE: display_id {display_id} ('{}') was closed due to pause/kill-switch or lockscreen policy change",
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
        let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
        if let Some(vd) = guard.get_mut(&display_id) {
            vd.last_used_ms = now_epoch_ms();
        }
    }

    /// Record human touch/key/paste interaction on `display_id`:
    /// - Extends 5s `HUMAN_ACTIVE_YIELD` window (`now + 5_000ms`),
    /// - Refreshes `last_used_ms` so idle reaper doesn't destroy an actively used VD,
    /// - Immediately clears `SnapshotCache` for THIS `display_id` ONLY so AI never acts on stale coords.
    /// Returns `Ok(true)` ONLY on initial transition into the yield window (caller skips redundant
    /// `VdStateEvent` spam during `ACTION_MOVE` drags).
    pub fn record_human_input(&self, display_id: u32) -> Result<bool> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: human VD input requires display_id > 0");
        }
        let cur_gen = self.android.worker_generation();
        let newly_yielding = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let Some(vd) = guard.get_mut(&display_id) else {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay");
            };
            if vd.worker_gen != cur_gen {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
            }
            let now = now_epoch_ms();
            let was_yielding = now < vd.human_yield_until_ms;
            vd.human_yield_until_ms = now.saturating_add(HUMAN_YIELD_DURATION_MS);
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
        let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
        let Some(vd) = guard.get_mut(&display_id) else {
            bail!("INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay");
        };
        if vd.worker_gen != cur_gen {
            bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
        }
        let now = now_epoch_ms();
        let was_yielding = now < vd.human_yield_until_ms;
        vd.human_yield_until_ms = 0;
        Ok(was_yielding)
    }

    /// Toggle per-VD manual takeover lock (`human_locked`) on `display_id` ONLY,
    /// invalidating stale snapshots on that VD.
    pub fn set_vd_human_lock(&self, display_id: u32, locked: bool) -> Result<bool> {
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: set_vd_human_lock requires display_id > 0");
        }
        let cur_gen = self.android.worker_generation();
        let changed = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let Some(vd) = guard.get_mut(&display_id) else {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} is not an active VirtualDisplay");
            };
            if vd.worker_gen != cur_gen {
                bail!("INVALID_DISPLAY_ID: display_id {display_id} belongs to a stale worker");
            }
            let changed = vd.human_locked != locked;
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
        if display_id == 0 {
            return Ok(());
        }
        let Some(vd) = self.active_vd(display_id) else {
            return Ok(());
        };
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
        Ok(())
    }

    /// Wake the `PeerRole::VdHost` IPC supervisor out of its reconnect backoff immediately.
    pub fn wake_vdhost_supervisor(&self) {
        self.vdhost_wake_notify.notify_one();
    }

    /// Register an initialized `/mcp/act` MCP peer to receive real-time `phone_mcp.vd_state`
    /// SSE notifications (`notifications/message` consumed silently by `phone-mcp-proxy`).
    pub fn register_act_mcp_peer(&self, peer: Peer<RoleServer>) -> u64 {
        let peer_id = self.act_peer_seq.fetch_add(1, Ordering::Relaxed);
        let mut guard = self
            .act_mcp_peers
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, p)| !p.is_transport_closed());
        while guard.len() >= MAX_ACT_MCP_PEERS {
            guard.remove(0);
        }
        guard.push((peer_id, peer));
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
        for vd in self.active_vds() {
            if Some(vd.display_id) == exclude_display_id {
                continue;
            }
            if vd.foreground_pkg.as_deref() == Some(pkg) {
                bail!(
                    "VD_APP_CONFLICT: package '{pkg}' is already active on virtual display {} ('{}')",
                    vd.display_id,
                    vd.name
                );
            }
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
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(id, _)| *id != peer_id);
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
                    registry
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .retain(|(id, _)| *id != peer_id);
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
        let peers: Vec<(u64, Peer<RoleServer>)> = {
            let mut guard = self
                .act_mcp_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(_, p)| !p.is_transport_closed());
            guard.clone()
        };
        if peers.is_empty() {
            return;
        }
        for (peer_id, peer) in peers {
            self.push_vd_state_to_single_act_peer(
                peer_id,
                peer,
                active_displays.clone(),
                act_paused,
            );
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
            .unwrap_or_else(|e| e.into_inner())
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
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let Some(vd) = guard.get_mut(&display_id) else {
                return false;
            };
            if vd.worker_gen != cur_gen {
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
        if self.kill_switch().act_paused {
            bail!("ACT_PAUSED_BY_USER: actuation is paused via kill-switch");
        }
        if display_id == 0 {
            bail!("INVALID_DISPLAY_ID: cannot relaunch on primary display 0");
        }
        let Some(vd) = self.active_vd(display_id) else {
            bail!("{}", self.format_inactive_vd_error(display_id));
        };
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
        self.check_tracked_vd_app_conflict(&pkg, Some(display_id))?;

        let other_vd_ids: Vec<u32> = self
            .active_vd_ids()
            .into_iter()
            .filter(|&id| id != display_id)
            .collect();

        #[cfg(test)]
        let mock_d0 = self
            .test_window_states
            .lock()
            .unwrap_or_else(|e| e.into_inner())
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

        // Bump per-VD app_epoch BEFORE launching so any in-flight 350ms post-Back probe is invalidated immediately!
        {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&display_id) {
                entry.app_epoch = entry.app_epoch.wrapping_add(1);
            }
        }

        let handled_by_test = {
            #[cfg(test)]
            {
                let mut guard = self
                    .test_relaunch_log
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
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
            let _ = self
                .wait_for_vd_app_ready(display_id, &pkg, Duration::from_millis(1_500))
                .await;
        }

        {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&display_id) {
                entry.app_exited = false;
                entry.app_epoch = entry.app_epoch.wrapping_add(1);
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
            let guard = self.vds.read().unwrap_or_else(|e| e.into_inner());
            guard.get(&display_id).is_some_and(|vd| {
                vd.foreground_pkg.as_deref() != Some(pkg) || vd.icon_sha256.is_none()
            })
        };
        if !needs_update {
            return false;
        }

        let cached = {
            let cache = self.icon_cache.read().unwrap_or_else(|e| e.into_inner());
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
                            .unwrap_or_else(|e| e.into_inner())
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
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            if let Some(vd) = guard.get_mut(&display_id) {
                let mut changed = false;
                let mut fg_changed = false;
                if vd.foreground_pkg.as_deref() != Some(pkg) {
                    vd.foreground_pkg = Some(pkg.to_string());
                    vd.app_epoch = vd.app_epoch.wrapping_add(1);
                    changed = true;
                    fg_changed = true;
                }
                if vd.app_exited {
                    vd.app_exited = false;
                    vd.app_epoch = vd.app_epoch.wrapping_add(1);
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
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd && entry.allow_lockscreen_vd;
        let human_yield_remaining_ms = entry
            .human_yield_until_ms
            .saturating_sub(now_epoch_ms())
            .max(0) as u64;
        VirtualDisplayInfo {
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
            .map(|e| self.entry_to_vd_info(e, fg_map.get(&e.display_id).cloned()))
            .collect();

        match role {
            PeerRole::Bridge => {
                let tx_opt = self
                    .bridge_push_tx
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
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
                let mut sent = self
                    .vdhost_sent_icons
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let tx_opt = self
                    .vdhost_push_tx
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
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
        let has_bridge = self
            .bridge_push_tx
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let has_vdhost = self
            .vdhost_push_tx
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some();
        let has_act_peers = {
            let mut guard = self
                .act_mcp_peers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.retain(|(_, p)| !p.is_transport_closed());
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

    /// Create or reuse a named VirtualDisplay in the 3-VD pool via warm `ShellHelper`.
    /// Omitted `width`/`height`/`dpi` preserve an existing same-name VD's live (e.g. Bubble-resized)
    /// dimensions rather than tearing it down and recreating it.
    pub async fn create_or_get_vd(
        &self,
        name: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
        dpi: Option<u32>,
    ) -> Result<(VirtualDisplayInfo, Vec<VirtualDisplayInfo>, bool)> {
        let clean_name = sanitize_vd_name(name);
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd;

        // Enforce 3-VD pool cap and human-control lock/yield before invoking ShellHelper:
        // if an existing same-name VD would be destroyed+recreated due to differing dimensions or flags,
        // prevent bypassing VD_HUMAN_LOCKED / HUMAN_ACTIVE_YIELD via resize-recreate.
        let existing = self.active_vds();
        let same_name = existing.iter().find(|e| e.name == clean_name);
        let (w, h, d) = resolve_vd_create_dims(same_name, width, height, dpi);
        if let Some(existing_vd) = same_name {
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
            .vd_create(&clean_name, w, h, d, allow_lockscreen)
            .await?;
        let display_id = resp
            .display_id
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("ShellHelper vd-create returned invalid display_id"))?;
        let actual_name = if resp.name.trim().is_empty() {
            clean_name
        } else {
            resp.name.trim().to_string()
        };
        let actual_w = resp.width.unwrap_or(w);
        let actual_h = resp.height.unwrap_or(h);
        let actual_d = resp.dpi.unwrap_or(d);

        let prev_entry = existing.iter().find(|e| e.display_id == display_id);
        let existing_seq = prev_entry.map(|e| e.created_seq).unwrap_or(0);

        self.insert_vd_entry(ManagedVdEntry {
            display_id,
            name: actual_name,
            width: actual_w,
            height: actual_h,
            dpi: actual_d,
            allow_lockscreen_vd: resp.allow_lockscreen,
            foreground_pkg: prev_entry.and_then(|e| e.foreground_pkg.clone()),
            app_label: prev_entry.and_then(|e| e.app_label.clone()),
            icon_sha256: prev_entry.and_then(|e| e.icon_sha256.clone()),
            icon_png_b64: prev_entry.and_then(|e| e.icon_png_b64.clone()),
            human_yield_until_ms: prev_entry.map(|e| e.human_yield_until_ms).unwrap_or(0),
            human_locked: prev_entry.is_some_and(|e| e.human_locked),
            app_exited: prev_entry.is_some_and(|e| e.app_exited),
            app_epoch: prev_entry.map(|e| e.app_epoch.wrapping_add(1)).unwrap_or(0),
            last_used_ms: now_epoch_ms(),
            worker_gen: self.android.worker_generation(),
            created_seq: existing_seq,
        })?;

        // Bootstrap live IVdSurface IBinder BEFORE broadcasting VdStateEvent so VdHost
        // already holds the zero-copy GPU Surface host when the Bubble appears.
        if self.vdhost_info().connected {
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
        let local = self.active_vds();
        if !local.is_empty() {
            let mut changed = false;
            match self.android.vd_list_if_running().await {
                Ok(Some(info)) if info.ok => {
                    let live_list: Vec<(u32, String, u32, u32, u32, bool)> = if !info.displays.is_empty() {
                        info.displays
                            .into_iter()
                            .filter(|d| d.display_id > 0)
                            .map(|d| (d.display_id, d.name, d.width, d.height, d.dpi, d.allow_lockscreen))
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
                        let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
                        let before = guard.len();
                        guard.retain(|id, _| live_ids.contains(id));
                        if guard.len() != before {
                            changed = true;
                        }
                        for (did, name, w, h, dpi, allow_ls) in live_list {
                            let prev = guard.get(&did).cloned();
                            let (last_used, created_seq) = prev
                                .as_ref()
                                .map(|e| (e.last_used_ms, e.created_seq))
                                .unwrap_or_else(|| {
                                    (now_epoch_ms(), self.vd_seq.fetch_add(1, Ordering::Relaxed))
                                });
                            guard.insert(
                                did,
                                ManagedVdEntry {
                                    display_id: did,
                                    name: if name.is_empty() {
                                        DEFAULT_VD_NAME.to_string()
                                    } else {
                                        name
                                    },
                                    width: w,
                                    height: h,
                                    dpi,
                                    allow_lockscreen_vd: allow_ls,
                                    foreground_pkg: prev.as_ref().and_then(|e| e.foreground_pkg.clone()),
                                    app_label: prev.as_ref().and_then(|e| e.app_label.clone()),
                                    icon_sha256: prev.as_ref().and_then(|e| e.icon_sha256.clone()),
                                    icon_png_b64: prev.as_ref().and_then(|e| e.icon_png_b64.clone()),
                                    human_yield_until_ms: prev
                                        .as_ref()
                                        .map(|e| e.human_yield_until_ms)
                                        .unwrap_or(0),
                                    human_locked: prev.as_ref().is_some_and(|e| e.human_locked),
                                    app_exited: prev.as_ref().is_some_and(|e| e.app_exited),
                                    app_epoch: prev.as_ref().map(|e| e.app_epoch).unwrap_or(0),
                                    last_used_ms: last_used,
                                    worker_gen: cur_gen,
                                    created_seq,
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
                    let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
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

        let stream_reason = if matches!(reason, VdCloseReason::ClosedByPause) {
            StreamStopReason::SensitiveOrPaused
        } else {
            StreamStopReason::VdDestroyed
        };
        self.cancel_vd_stream(target_id, stream_reason);
        self.clear_vd_gate_cache(Some(target_id));
        {
            let mut focus = self
                .preview_focus_display_id
                .write()
                .unwrap_or_else(|e| e.into_inner());
            if *focus == Some(target_id) {
                *focus = None;
            }
        }

        let removed_entry = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(&target_id)
        };
        if let Some(ref entry) = removed_entry {
            self.record_vd_tombstone(entry, reason);
        }
        let had_local = removed_entry.is_some();
        self.snapshots.clear_display(target_id);
        self.vd_ready_notify.notify_waiters();

        #[cfg(test)]
        {
            if let Some(ref mut log) = *self
                .test_destroy_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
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
            self.notify_vd_state_changed().await;
        }
        let ids = self.active_vd_ids();
        let fg_map = gate::probe_foreground_pkgs_for_displays(&ids).await;
        Ok((changed, self.virtual_displays_snapshot(&fg_map)))
    }

    /// Destroy ALL active VirtualDisplays cleanly (idempotent), recording `reason` tombstones.
    pub async fn destroy_all_vds(
        &self,
        remove_task: bool,
        reason: VdCloseReason,
    ) -> Result<usize> {
        let stream_reason = if matches!(reason, VdCloseReason::ClosedByPause) {
            StreamStopReason::SensitiveOrPaused
        } else {
            StreamStopReason::VdDestroyed
        };
        self.cancel_all_vd_streams(stream_reason);
        self.clear_vd_gate_cache(None);
        *self
            .preview_focus_display_id
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;

        let removed_entries: Vec<ManagedVdEntry> = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let mut entries: Vec<ManagedVdEntry> = guard.drain().map(|(_, e)| e).collect();
            entries.sort_by_key(|e| e.created_seq);
            entries
        };
        let local_count = removed_entries.len();
        for entry in &removed_entries {
            self.record_vd_tombstone(entry, reason);
        }
        self.snapshots.clear_non_primary_displays();
        self.vd_ready_notify.notify_waiters();

        #[cfg(test)]
        {
            if let Some(ref mut log) = *self
                .test_destroy_log
                .lock()
                .unwrap_or_else(|e| e.into_inner())
            {
                log.push((None, remove_task));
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
        let destroyed = local_count.max(worker_count);
        if destroyed > 0 {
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
                if idle_ms >= threshold_ms {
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
            let mut hook = self
                .test_register_surface_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner());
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
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let Some(vd) = guard.get_mut(&display_id) else {
                return false;
            };
            if vd.worker_gen != cur_gen {
                return false;
            }
            let diff = vd.width != width || vd.height != height || vd.dpi != dpi;
            vd.width = width;
            vd.height = height;
            vd.dpi = dpi;
            vd.last_used_ms = now_epoch_ms();
            diff
        };
        if changed {
            self.snapshots.clear_display(display_id);
        }
        changed
    }

    /// Process a single unsolicited async event pushed from `ShellHelper`'s stdout demux loop.
    pub async fn handle_shell_event(&self, ev: ShellHelperEvent) {
        match ev {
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
                    tracing::debug!(display_id, width, height, dpi, "updated VD dimensions from SurfaceView resize");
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
                        let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
                        if let Some(vd) = guard.get_mut(&display_id) {
                            vd.foreground_pkg = Some(pkg.to_string());
                            vd.app_exited = false;
                            vd.app_epoch = vd.app_epoch.wrapping_add(1);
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
                    tracing::debug!(worker_gen, "ShellHelper worker started while VdHost connected; registering surface host");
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
        self.rules.read().unwrap_or_else(|e| e.into_inner()).clone()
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
        let guard = self.rules.read().unwrap_or_else(|e| e.into_inner());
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

        let snapshot = {
            let mut guard = self.rules.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.iter_mut().find(|r| r.id == rule.id) {
                *existing = rule.clone();
            } else {
                guard.push(rule.clone());
            }
            guard.clone()
        };

        RulesFile { rules: snapshot }.save(&self.paths.rules_path)?;
        Ok(rule)
    }

    pub fn delete_rule(&self, rule_id: &str) -> Result<bool> {
        let (removed, snapshot) = {
            let mut guard = self.rules.write().unwrap_or_else(|e| e.into_inner());
            let before = guard.len();
            guard.retain(|r| r.id != rule_id);
            (guard.len() < before, guard.clone())
        };
        if removed {
            RulesFile { rules: snapshot }.save(&self.paths.rules_path)?;
        }
        Ok(removed)
    }

    pub async fn health_status(&self) -> HealthStatus {
        let stats = self.store.stats().await.unwrap_or(crate::storage::StorageStats {
            total_events: 0,
            unread_events: 0,
            latest_id: 0,
        });
        let ks = self.kill_switch();
        let bridge = self.bridge_info();
        let vdhost = self.vdhost_info();
        let rule_count = self.rules.read().unwrap_or_else(|e| e.into_inner()).len();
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

        HealthStatus {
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
        }
    }

    pub async fn write_health_file(&self) -> Result<()> {
        let status = self.health_status().await;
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
            state.evaluate_notification("com.tencent.mm", "群聊", "你好").action,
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
            state.evaluate_notification("com.tencent.mm", "AI 技术群", "开会").action,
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
            state.evaluate_notification("com.tencent.mm", "AI 技术群", "开会").action,
            RuleAction::Ignore
        );
        assert!(state.delete_rule(&ok_rule.id).unwrap());

        // 3-VD pool tracking + MAX_VIRTUAL_DISPLAYS_REACHED enforcement
        let wgen = state.android.worker_generation();
        for (idx, (did, name)) in [(3, "qq"), (4, "bili"), (5, "settings")].into_iter().enumerate() {
            state
                .insert_vd_entry(ManagedVdEntry {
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
        assert!(err_multi.contains("MULTIPLE_VIRTUAL_DISPLAYS_ACTIVE"), "got: {err_multi}");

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
        assert_eq!(h1.virtual_display.as_ref().and_then(|v| v.display_id), Some(3));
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
        assert_eq!((vd4_resized.width, vd4_resized.height, vd4_resized.dpi), (992, 1748, 440));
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
        let omitted_dim_res = state
            .create_or_get_vd(Some("bili"), None, None, None)
            .await;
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
            let mut guard = state.vds.write().unwrap();
            if let Some(v4) = guard.get_mut(&4) {
                v4.foreground_pkg = Some("tv.danmaku.bili".into());
            }
        }
        *state.test_destroy_log.lock().unwrap() = Some(Vec::new());
        state
            .handle_shell_event(ShellHelperEvent::VdTaskHandoff {
                display_id: 4,
                task_id: 1784,
                new_display_id: 0,
            })
            .await;
        assert!(!state.is_active_vd(4));
        assert_eq!(state.active_vd_ids(), vec![3, 5]);
        assert_eq!(
            *state.test_destroy_log.lock().unwrap(),
            Some(vec![(Some(4), false)])
        );
        let handoff_err = state.format_inactive_vd_error(4);
        assert!(
            handoff_err.contains("VD_HANDED_OFF_TO_USER")
                && handoff_err.contains("'bili'")
                && handoff_err.contains("pkg='tv.danmaku.bili'"),
            "got: {handoff_err}"
        );

        // 4. WorkerStarted while VdHost connected triggers register-surface-host & deduplicates
        *state.test_register_surface_calls.lock().unwrap() = Some(Vec::new());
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
        assert_eq!(state.test_register_surface_calls.lock().unwrap().as_ref().unwrap().len(), 1);

        // 5. Idle reaper destroys expired VD with remove_task=true & records IdleExpired tombstone,
        //    then destroy_all(true, ClosedByPause) records ClosedByPause tombstone.
        {
            let mut guard = state.vds.write().unwrap();
            if let Some(v3) = guard.get_mut(&3) {
                v3.last_used_ms = now_epoch_ms() - ((VD_IDLE_TIMEOUT_SECS as i64) + 5) * 1_000;
            }
        }
        assert_eq!(state.reap_idle_vds().await, 1);
        assert_eq!(state.active_vd_ids(), vec![5]);
        let idle_err = state.format_inactive_vd_error(3);
        assert!(
            idle_err.contains("VD_IDLE_EXPIRED") && idle_err.contains("600s") && idle_err.contains("'qq'"),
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
            *state.test_destroy_log.lock().unwrap(),
            Some(vec![(Some(4), false), (Some(3), true), (None, true)])
        );

        state.store.shutdown();
    }

    #[tokio::test]
    async fn vd_tombstones_cover_all_five_reasons_and_bound_at_ten_entries() {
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
            unknown_err.starts_with("INVALID_DISPLAY_ID:") && !unknown_err.contains("previously destroyed"),
            "got: {unknown_err}"
        );

        // 2. All 5 VdCloseReason variants produce exact structured error prefixes
        let cases = [
            (10, "idle_vd", None, VdCloseReason::IdleExpired, "VD_IDLE_EXPIRED:"),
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
            (13, "pause_vd", None, VdCloseReason::ClosedByPause, "VD_CLOSED_BY_PAUSE:"),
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
            let (destroyed, _) = state.destroy_vd_by_id(Some(did), true, reason).await.unwrap();
            assert!(destroyed);
            let tomb = state.recent_vd_tombstone(did).unwrap();
            assert_eq!(tomb.reason, reason);
            assert!(tomb.closed_at_ms > 0);
            let msg = state.format_inactive_vd_error(did);
            assert!(msg.starts_with(expected_prefix), "expected {expected_prefix}, got: {msg}");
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
        assert!(state.format_inactive_vd_error(100).starts_with("INVALID_DISPLAY_ID:"));
        for did in 102u32..112u32 {
            assert_eq!(
                state.recent_vd_tombstone(did).unwrap().reason,
                VdCloseReason::DismissedByUser
            );
            assert!(state.format_inactive_vd_error(did).starts_with("VD_DISMISSED_BY_USER:"));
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
        assert!(state.check_tracked_vd_app_conflict("tv.danmaku.bili", Some(84)).is_ok());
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

        // set_kill_switch invalidates cache immediately
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        assert!(!state.is_recent_vd_gate_ok(84));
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
        assert_eq!(state.request_desktop_preview(Some(84)).unwrap(), (1, Some(84)));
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
