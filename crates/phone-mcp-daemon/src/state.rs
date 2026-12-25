use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use phone_mcp_core::config::{DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::pqc::{
    PQC_KEX_NAME, PQC_SIG_NAME, hex_encode, hkdf_sha384_aes256_key, random_bytes,
    write_secret_file,
};
use phone_mcp_core::safety;
use phone_mcp_core::types::{
    CaptureRule, HealthStatus, KillSwitch, RuleAction, RuntimeMode, VirtualDisplayInfo,
};
use regex::Regex;
use zeroize::Zeroizing;

use crate::android::AndroidBridge;
use crate::gate;
use crate::screen_tree::SnapshotCache;
use crate::storage::EventStore;

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const VD_IDLE_TIMEOUT_SECS: u64 = 600;
pub const VD_NAME: &str = "prism_vd";

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct BridgeConnInfo {
    pub connected: bool,
    pub flavor: Option<String>,
    pub bridge_uid: Option<u32>,
    pub app_ver: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ManagedVdState {
    pub display_id: u32,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub allow_lockscreen_vd: bool,
    pub last_used_ms: i64,
    pub worker_gen: u64,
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
    pub vd_state: Arc<RwLock<Option<ManagedVdState>>>,
    pub started_at_ms: i64,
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
            vd_state: Arc::new(RwLock::new(None)),
            started_at_ms: now_ms,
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

    pub fn active_vd_state(&self) -> Option<ManagedVdState> {
        let cur_gen = self.android.worker_generation();
        let vd = self.vd_state.read().unwrap_or_else(|e| e.into_inner()).clone()?;
        if vd.worker_gen != cur_gen {
            // ShellHelper restarted; Android destroyed the previous process's VirtualDisplay.
            *self.vd_state.write().unwrap_or_else(|e| e.into_inner()) = None;
            self.snapshots.clear_display(vd.display_id);
            return None;
        }
        Some(vd)
    }

    pub fn active_vd_id(&self) -> Option<u32> {
        self.active_vd_state().map(|v| v.display_id)
    }

    /// Effective lockscreen allowance for `display_id`: requires BOTH live KillSwitch opt-in
    /// AND that the active VirtualDisplay instance itself was actually created with `allow_lockscreen=true`.
    pub fn effective_vd_allow_lockscreen(&self, display_id: u32) -> bool {
        if display_id == 0 {
            return false;
        }
        self.kill_switch().allow_lockscreen_vd
            && self
                .active_vd_state()
                .is_some_and(|vd| vd.display_id == display_id && vd.allow_lockscreen_vd)
    }

    pub fn set_vd_state(&self, vd: Option<ManagedVdState>) {
        let old = {
            let mut guard = self.vd_state.write().unwrap_or_else(|e| e.into_inner());
            let prev = guard.clone();
            *guard = vd;
            prev
        };
        if let Some(prev) = old {
            let new_id = self.active_vd_id();
            if new_id != Some(prev.display_id) {
                self.snapshots.clear_display(prev.display_id);
            }
        }
    }

    pub fn touch_vd(&self, display_id: u32) {
        let mut guard = self.vd_state.write().unwrap_or_else(|e| e.into_inner());
        if let Some(ref mut vd) = *guard
            && vd.display_id == display_id
        {
            vd.last_used_ms = now_epoch_ms();
        }
    }

    pub fn virtual_display_info(&self, foreground_pkg: Option<String>) -> VirtualDisplayInfo {
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd;
        match self.active_vd_state() {
            Some(vd) => VirtualDisplayInfo {
                active: true,
                display_id: Some(vd.display_id),
                width: Some(vd.width),
                height: Some(vd.height),
                dpi: Some(vd.dpi),
                foreground_pkg,
                idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
                allow_lockscreen_vd: vd.allow_lockscreen_vd && allow_lockscreen,
            },
            None => VirtualDisplayInfo {
                active: false,
                display_id: None,
                width: None,
                height: None,
                dpi: None,
                foreground_pkg: None,
                idle_timeout_secs: VD_IDLE_TIMEOUT_SECS,
                allow_lockscreen_vd: allow_lockscreen,
            },
        }
    }

    /// Create or reuse the singleton managed VirtualDisplay via warm `ShellHelper`.
    pub async fn create_or_get_vd(
        &self,
        width: u32,
        height: u32,
        dpi: u32,
    ) -> Result<(VirtualDisplayInfo, bool)> {
        let w = width.clamp(360, 2160);
        let h = height.clamp(360, 4096);
        let d = dpi.clamp(120, 640);
        let allow_lockscreen = self.kill_switch().allow_lockscreen_vd;

        let resp = self
            .android
            .vd_create(w, h, d, VD_NAME, allow_lockscreen)
            .await?;
        let display_id = resp
            .display_id
            .filter(|&id| id > 0)
            .ok_or_else(|| anyhow!("ShellHelper vd-create returned invalid display_id"))?;
        let actual_w = resp.width.unwrap_or(w);
        let actual_h = resp.height.unwrap_or(h);
        let actual_d = resp.dpi.unwrap_or(d);

        self.set_vd_state(Some(ManagedVdState {
            display_id,
            width: actual_w,
            height: actual_h,
            dpi: actual_d,
            allow_lockscreen_vd: resp.allow_lockscreen,
            last_used_ms: now_epoch_ms(),
            worker_gen: self.android.worker_generation(),
        }));
        let _ = self.write_health_file().await;

        let fg = gate::probe_display_foreground_pkg(display_id).await;
        Ok((self.virtual_display_info(fg), resp.created))
    }

    /// Reconcile local `vd_state` against live `ShellHelper` `vd-info` and probe foreground pkg.
    pub async fn sync_vd_status(&self) -> VirtualDisplayInfo {
        if let Some(vd) = self.active_vd_state() {
            match self.android.vd_info_if_running().await {
                Ok(Some(info)) if info.ok && info.active => {
                    if let Some(did) = info.display_id
                        && did > 0
                    {
                        self.set_vd_state(Some(ManagedVdState {
                            display_id: did,
                            width: info.width.unwrap_or(vd.width),
                            height: info.height.unwrap_or(vd.height),
                            dpi: info.dpi.unwrap_or(vd.dpi),
                            allow_lockscreen_vd: info.allow_lockscreen,
                            last_used_ms: vd.last_used_ms,
                            worker_gen: self.android.worker_generation(),
                        }));
                        let fg = gate::probe_display_foreground_pkg(did).await;
                        return self.virtual_display_info(fg);
                    }
                }
                Ok(None) | Ok(Some(_)) => {
                    self.set_vd_state(None);
                    let _ = self.write_health_file().await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "vd-info check failed; clearing stale VD state");
                    self.set_vd_state(None);
                    let _ = self.write_health_file().await;
                }
            }
        }
        self.virtual_display_info(None)
    }

    /// Destroy any active managed VirtualDisplay cleanly (no-op if none active).
    pub async fn destroy_vd(&self) -> Result<bool> {
        let had_local = self.active_vd_state().is_some();
        let worker_destroyed = match self.android.vd_destroy().await {
            Ok(d) => d,
            Err(e) => {
                tracing::warn!(error = %e, "ShellHelper vd-destroy returned error; clearing local VD state");
                false
            }
        };
        if had_local || worker_destroyed {
            self.set_vd_state(None);
            let _ = self.write_health_file().await;
            return Ok(true);
        }
        Ok(false)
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
            event_count: stats.total_events,
            rule_count,
            listen_addr: self.config.listen_addr.clone(),
            pqc_kex: PQC_KEX_NAME.to_string(),
            pqc_sig: PQC_SIG_NAME.to_string(),
            virtual_display: Some(self.virtual_display_info(None)),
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
    async fn rules_reject_hard_denied_and_default_deny() {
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
        });
        assert_eq!(
            state.evaluate_notification("com.tencent.mm", "AI 技术群", "开会").action,
            RuleAction::Ignore
        );

        assert!(state.delete_rule(&ok_rule.id).unwrap());

        // VirtualDisplay state tracking + health_status exposure (allow_lockscreen_vd defaults false)
        let h0 = state.health_status().await;
        assert!(!h0.allow_lockscreen_vd);
        assert_eq!(h0.virtual_display.as_ref().map(|v| v.active), Some(false));
        assert_eq!(
            h0.virtual_display.as_ref().map(|v| v.allow_lockscreen_vd),
            Some(false)
        );
        assert_eq!(
            h0.virtual_display.as_ref().map(|v| v.idle_timeout_secs),
            Some(VD_IDLE_TIMEOUT_SECS)
        );
        state.set_vd_state(Some(ManagedVdState {
            display_id: 3,
            width: 1080,
            height: 2340,
            dpi: 440,
            allow_lockscreen_vd: false,
            last_used_ms: now_epoch_ms(),
            worker_gen: state.android.worker_generation(),
        }));
        let h1 = state.health_status().await;
        assert_eq!(h1.virtual_display.as_ref().map(|v| v.active), Some(true));
        assert_eq!(h1.virtual_display.as_ref().and_then(|v| v.display_id), Some(3));
        // Even if KillSwitch.allow_lockscreen_vd were flipped true without recreating VD,
        // effective_vd_allow_lockscreen MUST remain false for a 0x0001EDCB (allow_lockscreen_vd=false) VD!
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
        });
        assert!(!state.effective_vd_allow_lockscreen(3));
        assert!(state.destroy_vd().await.unwrap());
        assert!(state.active_vd_id().is_none());

        state.store.shutdown();
    }
}
