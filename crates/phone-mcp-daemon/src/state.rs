use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::config::{DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::ipc::IpcMessage;
use phone_mcp_core::pqc::{
    PQC_KEX_NAME, PQC_SIG_NAME, hex_encode, hkdf_sha384_aes256_key, random_bytes,
    write_secret_file,
};
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    CaptureRule, HealthStatus, KillSwitch, RuleAction, RuntimeMode, VirtualDisplayInfo,
};
use regex::Regex;
use tokio::sync::mpsc::UnboundedSender;
use zeroize::Zeroizing;

use crate::android::AndroidBridge;
use crate::gate;
use crate::image_som;
use crate::screen_tree::SnapshotCache;
use crate::storage::EventStore;

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MAX_VIRTUAL_DISPLAYS: usize = 3;
pub const VD_IDLE_TIMEOUT_SECS: u64 = 600;
pub const DEFAULT_VD_NAME: &str = "default";

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct BridgeConnInfo {
    pub connected: bool,
    pub flavor: Option<String>,
    pub bridge_uid: Option<u32>,
    pub app_ver: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ManagedVdEntry {
    pub display_id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub allow_lockscreen_vd: bool,
    pub last_used_ms: i64,
    pub worker_gen: u64,
    pub created_seq: u64,
}

#[derive(Debug, Clone)]
pub struct MatchedRule {
    pub action: RuleAction,
    pub pseudonymize: bool,
}

/// Unified outcome of a guarded VirtualDisplay preview frame grab
/// (shared by `GET /internal/vd/.../frame` and `ui_rpc` `get_vd_frame`).
#[derive(Debug)]
pub enum VdFrameOutcome {
    NoActiveVd,
    Blocked {
        display_id: u32,
        name: String,
        reason: String,
        displays: Vec<VirtualDisplayInfo>,
    },
    Frame {
        display_id: u32,
        name: String,
        foreground_pkg: String,
        jpeg_bytes: Vec<u8>,
        width: u32,
        height: u32,
        displays: Vec<VirtualDisplayInfo>,
    },
}

#[cfg(test)]
#[derive(Debug, Clone)]
pub enum TestVdFrameBehavior {
    Blocked(String),
    Png {
        foreground_pkg: String,
        png_bytes: Vec<u8>,
    },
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
    pub vds: Arc<RwLock<HashMap<u32, ManagedVdEntry>>>,
    vd_seq: Arc<AtomicU64>,
    bridge_push_tx: Arc<RwLock<Option<UnboundedSender<IpcMessage>>>>,
    pub started_at_ms: i64,
    #[cfg(test)]
    pub test_vd_frame_hook: Arc<RwLock<Option<TestVdFrameBehavior>>>,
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
        let android = AndroidBridge::new(mode == RuntimeMode::Root);

        // Strip any rule that violates immutable Layer 1 hard deny-list on load
        let clean_rules: Vec<CaptureRule> = rules
            .into_iter()
            .filter(|r| !safety::is_hard_denied_package(&r.package))
            .collect();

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
            vds: Arc::new(RwLock::new(HashMap::new())),
            vd_seq: Arc::new(AtomicU64::new(1)),
            bridge_push_tx: Arc::new(RwLock::new(None)),
            started_at_ms: now_ms,
            #[cfg(test)]
            test_vd_frame_hook: Arc::new(RwLock::new(None)),
        })
    }

    pub fn kill_switch(&self) -> KillSwitch {
        *self.kill_switch.read().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_kill_switch(&self, ks: KillSwitch) {
        *self.kill_switch.write().unwrap_or_else(|e| e.into_inner()) = ks;
    }

    pub fn set_bridge_connected(&self, info: BridgeConnInfo) {
        *self.bridge.write().unwrap_or_else(|e| e.into_inner()) = info;
    }

    pub fn bridge_info(&self) -> BridgeConnInfo {
        self.bridge.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn set_bridge_push_tx(&self, tx: Option<UnboundedSender<IpcMessage>>) {
        *self.bridge_push_tx.write().unwrap_or_else(|e| e.into_inner()) = tx;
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
        guard.insert(entry.display_id, entry);
        Ok(())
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

    pub fn inactive_vd_info(&self) -> VirtualDisplayInfo {
        VirtualDisplayInfo {
            active: false,
            display_id: None,
            name: String::new(),
            width: None,
            height: None,
            dpi: None,
            foreground_pkg: None,
            idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
            allow_lockscreen_vd: self.kill_switch().allow_lockscreen_vd,
        }
    }

    pub fn entry_to_vd_info(
        &self,
        entry: &ManagedVdEntry,
        foreground_pkg: Option<String>,
    ) -> VirtualDisplayInfo {
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd && entry.allow_lockscreen_vd;
        VirtualDisplayInfo {
            active: true,
            display_id: Some(entry.display_id),
            name: entry.name.clone(),
            width: Some(entry.width),
            height: Some(entry.height),
            dpi: Some(entry.dpi),
            foreground_pkg,
            idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
            allow_lockscreen_vd: allow_lockscreen,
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

    /// Build a `VdStateEvent` message capturing current active VDs, bubble toggle, and act_paused.
    pub async fn build_vd_state_event(&self) -> IpcMessage {
        let entries = self.active_vds();
        let ids: Vec<u32> = entries.iter().map(|e| e.display_id).collect();
        let fg_map = if ids.is_empty() {
            HashMap::new()
        } else {
            gate::probe_foreground_pkgs_for_displays(&ids).await
        };
        let active_displays = entries
            .iter()
            .map(|e| self.entry_to_vd_info(e, fg_map.get(&e.display_id).cloned()))
            .collect();
        let ks = self.kill_switch();
        IpcMessage::VdStateEvent {
            active_displays,
            vd_bubble_enabled: ks.vd_bubble_enabled,
            act_paused: ks.act_paused,
        }
    }

    /// Proactively push `VdStateEvent` to the connected `phone-bridge` session (non-blocking).
    pub async fn notify_vd_state_changed(&self) {
        let tx_opt = self
            .bridge_push_tx
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(tx) = tx_opt {
            let ev = self.build_vd_state_event().await;
            let _ = tx.send(ev);
        }
    }

    /// Create or reuse a named VirtualDisplay in the 3-VD pool via warm `ShellHelper`.
    pub async fn create_or_get_vd(
        &self,
        name: Option<&str>,
        width: u32,
        height: u32,
        dpi: u32,
    ) -> Result<(VirtualDisplayInfo, Vec<VirtualDisplayInfo>, bool)> {
        let clean_name = sanitize_vd_name(name);
        let w = width.clamp(360, 2160);
        let h = height.clamp(360, 4096);
        let d = dpi.clamp(120, 640);
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd;

        // Enforce 3-VD pool cap before invoking ShellHelper if creating a brand-new name
        let existing = self.active_vds();
        let has_same_name = existing.iter().any(|e| e.name == clean_name);
        if !has_same_name && existing.len() >= MAX_VIRTUAL_DISPLAYS {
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

        let existing_seq = existing
            .iter()
            .find(|e| e.display_id == display_id)
            .map(|e| e.created_seq)
            .unwrap_or(0);

        self.insert_vd_entry(ManagedVdEntry {
            display_id,
            name: actual_name,
            width: actual_w,
            height: actual_h,
            dpi: actual_d,
            allow_lockscreen_vd: resp.allow_lockscreen,
            last_used_ms: now_epoch_ms(),
            worker_gen: self.android.worker_generation(),
            created_seq: existing_seq,
        })?;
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
                            let existing_last = guard
                                .get(&did)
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
                                    last_used_ms: existing_last.0,
                                    worker_gen: cur_gen,
                                    created_seq: existing_last.1,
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
    pub async fn destroy_vd_by_id(
        &self,
        display_id: Option<u32>,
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

        let had_local = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            guard.remove(&target_id).is_some()
        };
        self.snapshots.clear_display(target_id);

        let worker_destroyed = match self.android.vd_destroy_one(target_id).await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(
                    display_id = target_id,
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

    /// Destroy ALL active VirtualDisplays cleanly (idempotent).
    pub async fn destroy_all_vds(&self) -> Result<usize> {
        let local_count = {
            let mut guard = self.vds.write().unwrap_or_else(|e| e.into_inner());
            let n = guard.len();
            guard.clear();
            n
        };
        self.snapshots.clear_non_primary_displays();

        let worker_count = match self.android.vd_destroy_all().await {
            Ok(n) => n,
            Err(e) => {
                tracing::warn!(error = %e, "ShellHelper vd-destroy(all) returned error; local pool cleared");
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
            if matches!(self.destroy_vd_by_id(Some(did)).await, Ok((true, _))) {
                reaped += 1;
            }
        }
        reaped
    }

    /// Guarded live preview frame grab shared by `GET /internal/vd/.../frame` and `ui_rpc` `get_vd_frame`.
    /// Enforces Layer 1/2 `check_display_context` BEFORE grabbing pixels, NEVER mutates `SnapshotCache`,
    /// and does NOT reset the 600s idle reaper timer.
    pub async fn capture_guarded_vd_frame(
        &self,
        requested_display_id: Option<u32>,
        fallback_to_first: bool,
        max_width: u32,
        quality: u8,
    ) -> Result<VdFrameOutcome> {
        let active = self.active_vds();
        if active.is_empty() {
            return Ok(VdFrameOutcome::NoActiveVd);
        }

        let target = match requested_display_id {
            Some(did) => match active.iter().find(|v| v.display_id == did) {
                Some(entry) => entry.clone(),
                None if fallback_to_first => active[0].clone(),
                None => return Ok(VdFrameOutcome::NoActiveVd),
            },
            None => active[0].clone(),
        };

        let empty_fg = HashMap::new();
        let displays_meta = self.virtual_displays_snapshot(&empty_fg);

        #[cfg(test)]
        let test_hook = self
            .test_vd_frame_hook
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        #[cfg(test)]
        if let Some(hook) = test_hook {
            return match hook {
                TestVdFrameBehavior::Blocked(reason) => Ok(VdFrameOutcome::Blocked {
                    display_id: target.display_id,
                    name: target.name,
                    reason,
                    displays: displays_meta,
                }),
                TestVdFrameBehavior::Png {
                    foreground_pkg,
                    png_bytes,
                } => {
                    let (jpeg_bytes, width, height) = tokio::task::spawn_blocking(move || {
                        image_som::encode_preview_jpeg(&png_bytes, max_width, quality)
                    })
                    .await
                    .context("preview jpeg join error")??;
                    let mut fg_map = HashMap::new();
                    fg_map.insert(target.display_id, foreground_pkg.clone());
                    Ok(VdFrameOutcome::Frame {
                        display_id: target.display_id,
                        name: target.name,
                        foreground_pkg,
                        jpeg_bytes,
                        width,
                        height,
                        displays: self.virtual_displays_snapshot(&fg_map),
                    })
                }
            };
        }

        let effective_lockscreen = self.effective_vd_allow_lockscreen(target.display_id);
        let win_state = match gate::check_display_context(
            target.display_id,
            Some(target.display_id),
            effective_lockscreen,
        )
        .await
        {
            Ok(ws) => ws,
            Err(e) => {
                return Ok(VdFrameOutcome::Blocked {
                    display_id: target.display_id,
                    name: target.name,
                    reason: e.to_string(),
                    displays: displays_meta,
                });
            }
        };

        let raw_png = self.android.vd_grab_png(target.display_id).await?;
        let (jpeg_bytes, width, height) = tokio::task::spawn_blocking(move || {
            image_som::encode_preview_jpeg(&raw_png, max_width, quality)
        })
        .await
        .context("preview jpeg worker join error")??;

        let mut fg_map = HashMap::new();
        if !win_state.foreground_pkg.is_empty() {
            fg_map.insert(target.display_id, win_state.foreground_pkg.clone());
        }
        Ok(VdFrameOutcome::Frame {
            display_id: target.display_id,
            name: target.name,
            foreground_pkg: win_state.foreground_pkg,
            jpeg_bytes,
            width,
            height,
            displays: self.virtual_displays_snapshot(&fg_map),
        })
    }

    pub fn list_rules(&self) -> Vec<CaptureRule> {
        self.rules.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Default-Deny notification rule evaluation.
    /// Layer 1 hard-denied packages and active kill-switch ALWAYS resolve to `Ignore`.
    pub fn evaluate_notification(&self, package: &str, title: &str, body: &str) -> MatchedRule {
        if self.kill_switch().capture_paused || safety::is_hard_denied_package(package) {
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
        if safety::is_hard_denied_package(&rule.package) {
            bail!(
                "package '{}' is in immutable Layer 1 sensitive deny-list and cannot be captured",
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

        // Hard-denied bank package must be rejected on upsert
        let bank_rule = CaptureRule {
            id: "".into(),
            package: "com.chinamworld.bocmbci".into(),
            title_regex: None,
            body_regex: None,
            action: RuleAction::CaptureOnly,
            pseudonymize: true,
            enabled: true,
        };
        assert!(state.upsert_rule(bank_rule).is_err());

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
                    last_used_ms: now_epoch_ms() - (idx as i64) * 1000,
                    worker_gen: wgen,
                    created_seq: 0,
                })
                .unwrap();
        }
        assert_eq!(state.active_vd_ids(), vec![3, 4, 5]);

        // 4th distinct VD MUST fail with MAX_VIRTUAL_DISPLAYS_REACHED
        let err = state
            .create_or_get_vd(Some("fourth"), 1080, 2340, 440)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("MAX_VIRTUAL_DISPLAYS_REACHED"), "got: {err}");

        // Destroying without display_id when >1 active MUST ask for display_id or destroy_all
        let err_multi = state.destroy_vd_by_id(None).await.unwrap_err().to_string();
        assert!(err_multi.contains("MULTIPLE_VIRTUAL_DISPLAYS_ACTIVE"), "got: {err_multi}");

        // Effective lockscreen guard stays false for a non-lockscreen VD even if KillSwitch flips
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        assert!(!state.effective_vd_allow_lockscreen(3));

        // HealthStatus exposes all 3 VDs + first VD backward compat
        let h1 = state.health_status().await;
        assert_eq!(h1.virtual_displays.len(), 3);
        assert_eq!(h1.virtual_display.as_ref().and_then(|v| v.display_id), Some(3));
        assert!(h1.vd_bubble_enabled);

        // Destroy one, test per-VD idle reaper (reaps only expired VD, leaves fresh sibling alive), then destroy_all
        let (destroyed, rem) = state.destroy_vd_by_id(Some(4)).await.unwrap();
        assert!(destroyed);
        assert_eq!(rem.len(), 2);
        {
            let mut guard = state.vds.write().unwrap();
            if let Some(v3) = guard.get_mut(&3) {
                v3.last_used_ms = now_epoch_ms() - ((VD_IDLE_TIMEOUT_SECS as i64) + 5) * 1_000;
            }
        }
        assert_eq!(state.reap_idle_vds().await, 1);
        assert_eq!(state.active_vd_ids(), vec![5]);
        assert_eq!(state.destroy_all_vds().await.unwrap(), 1);
        assert!(state.active_vd_ids().is_empty());

        state.store.shutdown();
    }
}
