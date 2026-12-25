use std::sync::{Arc, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use phone_mcp_core::config::{DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::pqc::{
    PQC_KEX_NAME, PQC_SIG_NAME, hex_encode, hkdf_sha384_aes256_key, random_bytes,
    write_secret_file,
};
use phone_mcp_core::safety;
use phone_mcp_core::types::{CaptureRule, HealthStatus, KillSwitch, RuleAction, RuntimeMode};
use regex::Regex;
use zeroize::Zeroizing;

use crate::android::AndroidBridge;
use crate::screen_tree::SnapshotCache;
use crate::storage::EventStore;

pub const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone, Default)]
#[allow(dead_code)]
pub struct BridgeConnInfo {
    pub connected: bool,
    pub flavor: Option<String>,
    pub bridge_uid: Option<u32>,
    pub app_ver: Option<String>,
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
            event_count: stats.total_events,
            rule_count,
            listen_addr: self.config.listen_addr.clone(),
            pqc_kex: PQC_KEX_NAME.to_string(),
            pqc_sig: PQC_SIG_NAME.to_string(),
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
        });
        assert_eq!(
            state.evaluate_notification("com.tencent.mm", "AI 技术群", "开会").action,
            RuleAction::Ignore
        );

        assert!(state.delete_rule(&ok_rule.id).unwrap());
        state.store.shutdown();
    }
}
