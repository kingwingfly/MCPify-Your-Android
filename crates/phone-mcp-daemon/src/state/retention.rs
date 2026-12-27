use super::*;
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub(super) struct Limits {
    days: u32,
    max_events: u64,
}
impl Limits {
    pub fn load(paths: &ModePaths, config: &DaemonConfig) -> Result<Self> {
        let path = paths.data_dir.join("retention.json");
        if !path.try_exists()? {
            return Ok(Self {
                days: config.retention_days.max(1),
                max_events: config.max_events,
            });
        }
        let limits: Self = serde_json::from_slice(&std::fs::read(path)?)?;
        limits.validate()?;
        Ok(limits)
    }
    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            (1..=3650).contains(&self.days) && (1..=500_000).contains(&self.max_events),
            "INVALID_RETENTION"
        );
        Ok(())
    }
    pub fn cutoff(&self) -> i64 {
        now_epoch_ms().saturating_sub(i64::from(self.days) * 86_400_000)
    }
}
impl DaemonState {
    pub fn retention_status(&self) -> serde_json::Value {
        let mut size = 0;
        for ext in ["db", "db-wal", "db-shm"] {
            size += std::fs::metadata(self.paths.db_path.with_extension(ext))
                .map(|s| s.len())
                .unwrap_or(0);
        }
        let limits = *self.retention.read();
        serde_json::json!({"days":limits.days,"max_events":limits.max_events,"db_bytes":size})
    }
    pub async fn reap_events(&self) -> Result<u64> {
        let _lock = self.retention_lock.lock().await;
        let limits = *self.retention.read();
        self.store
            .purge_older_than(limits.cutoff(), limits.max_events)
            .await
    }
    pub async fn set_retention(&self, raw: serde_json::Value) -> Result<serde_json::Value> {
        let limits: Limits = serde_json::from_value(raw)?;
        limits.validate()?;
        if crate::gate::probe_keyguard_locked().await {
            bail!("PHONE_LOCKED");
        }
        let _lock = self.retention_lock.lock().await;
        write_secret_file(
            &self.paths.data_dir.join("retention.json"),
            &serde_json::to_vec(&limits)?,
        )?;
        *self.retention.write() = limits;
        let deleted = self
            .store
            .purge_older_than(limits.cutoff(), limits.max_events)
            .await?;
        let mut status = self.retention_status();
        status["deleted"] = deleted.into();
        Ok(status)
    }
}
