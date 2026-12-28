//! Agent activity is owner-local and lives only for the lifetime of this service.
use super::{DaemonState, now_epoch_ms};
use crate::gate::DeviceWindowState;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    config::{AgentPolicy, AllowedClients},
    types::ClientRole,
};

#[derive(Default)]
pub(super) struct Activity {
    count: usize,
    lan: usize,
    last_ms: i64,
}

pub struct LiveSession {
    state: DaemonState,
    lan: bool,
}
impl Drop for LiveSession {
    fn drop(&mut self) {
        if let Some(id) = &self.state.agent_id
            && let Some(row) = self.state.activity.lock().get_mut(id)
        {
            row.count = row.count.saturating_sub(1);
            row.lan = row.lan.saturating_sub(usize::from(self.lan));
            row.last_ms = now_epoch_ms();
        }
    }
}

impl DaemonState {
    // The listener accepted this socket. A tunnel can be USB, wireless ADB
    // or another local forward, so only the separate LAN listener is named.
    pub fn session_open(&self, lan: bool) -> LiveSession {
        if let Some(id) = &self.agent_id {
            let mut activity = self.activity.lock();
            let row = activity.entry(id.clone()).or_default();
            row.count += 1;
            row.lan += usize::from(lan);
            row.last_ms = now_epoch_ms();
        }
        LiveSession {
            state: self.clone(),
            lan,
        }
    }
    pub fn record_request(&self) {
        if let Some(id) = &self.agent_id
            && let Some(row) = self.activity.lock().get_mut(id)
        {
            row.last_ms = now_epoch_ms();
        }
    }

    /// Message reads require the exact live Readonly leaf, even if an old MCP
    /// session survives a policy edit or renewal on the same display scope.
    pub(crate) fn shared_policy(&self, pin: &[u8; 48]) -> Option<AgentPolicy> {
        let id = self.agent_id.as_deref()?;
        if self.mode != phone_mcp_core::types::RuntimeMode::Root
            || !self.paths.pki_dir.join("authority.json").is_file()
        {
            return None;
        }
        let clients = AllowedClients::load(&self.paths.allowed_clients_path).ok()?;
        let leaf = clients.find_by_sha384(pin)?;
        (leaf.role == ClientRole::Readonly
            && leaf.scope() == Some(id)
            && !leaf.policy.shared_threads.is_empty())
        .then(|| leaf.policy.clone())
    }

    pub(crate) fn agent_policy(&self) -> Result<AgentPolicy> {
        let Some(id) = self.agent_id.as_deref() else {
            return Ok(AgentPolicy::default());
        };
        let clients = AllowedClients::load(&self.paths.allowed_clients_path)
            .map_err(|_| anyhow::anyhow!("AGENT_POLICY_UNAVAILABLE"))?;
        clients
            .clients
            .into_iter()
            .find(|c| c.scope() == Some(id) && c.role == ClientRole::Act && c.is_current())
            .map(|c| c.policy)
            .context("AGENT_INACTIVE")
    }
    pub fn has_app_limits(&self) -> bool {
        !self.agent_policy().is_ok_and(|p| p.packages.is_none())
    }
    pub fn check_app(&self, pkg: &str) -> Result<()> {
        ensure!(self.agent_policy()?.allows(pkg), "APP_NOT_ALLOWED");
        Ok(())
    }
    pub fn check_window_apps(&self, w: &DeviceWindowState) -> Result<()> {
        let policy = self.agent_policy()?;
        ensure!(
            policy.allows(&w.foreground_pkg)
                && w.visible_windows
                    .iter()
                    .filter(|v| v.display_id == w.display_id && v.is_on_screen)
                    .all(|v| policy.allows(&v.package)),
            "APP_NOT_ALLOWED"
        );
        Ok(())
    }

    pub fn agent_inventory(
        &self,
        foreground: &std::collections::HashMap<u32, String>,
    ) -> Result<serde_json::Value> {
        let mut report = crate::authority::inventory(&self.paths)?;
        report["operations"] = serde_json::Value::Array(self.approval_list());
        report["phone_approval"] = true.into();
        report["message_subscriptions"] =
            (self.mode == phone_mcp_core::types::RuntimeMode::Root).into();
        report["conversation_sharing"] =
            (self.mode == phone_mcp_core::types::RuntimeMode::Root).into();
        report["resolved_groups"] = (self.mode == phone_mcp_core::types::RuntimeMode::Root).into();
        report["approval_history"] = (self.mode == phone_mcp_core::types::RuntimeMode::Root).into();
        let clients = AllowedClients::load(&self.paths.allowed_clients_path)?;
        let displays = self.active_vds();
        if let Some(rows) = report["agents"].as_array_mut() {
            let activity = self.activity.lock();
            for row in rows {
                let Some(scope) = clients
                    .clients
                    .iter()
                    .find(|c| row["sha384"] == c.sha384)
                    .and_then(|c| c.scope())
                else {
                    continue;
                };
                if let Some(pin) = row["sha384"].as_str() {
                    row["temporary_grants"] = self.temporary_grants(pin);
                }
                let entry = activity.get(scope);
                row["online"] = entry.is_some_and(|r| r.count > 0).into();
                row["lan_connected"] = entry.is_some_and(|r| r.lan > 0).into();
                row["last_ms"] = entry.map(|r| r.last_ms).into();
                row["displays"]=serde_json::json!(displays.iter().filter(|d|d.owner.as_deref()==Some(scope)).map(|d|
                    serde_json::json!({"id":d.display_id,"package":foreground.get(&d.display_id).or(d.foreground_pkg.as_ref()),"exited":d.app_exited})
                ).collect::<Vec<_>>());
            }
        }
        report["last_lan"] = std::fs::read_to_string(self.paths.data_dir.join("last-lan.txt"))
            .ok()
            .and_then(|raw| raw.parse::<std::net::SocketAddrV4>().ok())
            .map(|x| x.to_string())
            .into();
        report["lan_addresses"] = serde_json::json!(crate::lan::choices(self));
        let listener = self.lan.borrow();
        report["lan"] = listener.as_ref().map(|l| l.addr.to_string()).into();
        report["lan_discovery"] = listener.as_ref().is_some_and(|l| l.discoverable()).into();
        Ok(report)
    }
}
