//! Connection counts belong to a paired identity. They include probes and viewers,
//! so they cannot identify or count individual agents or applications.
use super::{DaemonState, now_epoch_ms};
use crate::gate::DeviceWindowState;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    config::{AllowedClientEntry, AllowedClients, IdentityPolicy},
    types::ClientRole,
};

#[derive(Default)]
pub(super) struct Activity {
    readonly: usize,
    act: usize,
    lan: usize,
    last_ms: i64,
}

impl Activity {
    fn count_mut(&mut self, role: ClientRole) -> &mut usize {
        match role {
            ClientRole::Readonly => &mut self.readonly,
            ClientRole::Act => &mut self.act,
        }
    }
}

pub struct LiveSession {
    state: DaemonState,
    role: ClientRole,
    lan: bool,
}
impl Drop for LiveSession {
    fn drop(&mut self) {
        if let Some(id) = &self.state.identity_scope
            && let Some(row) = self.state.activity.lock().get_mut(id)
        {
            let count = row.count_mut(self.role);
            *count = count.saturating_sub(1);
            row.lan = row.lan.saturating_sub(usize::from(self.lan));
            row.last_ms = now_epoch_ms();
        }
    }
}

impl DaemonState {
    // The listener accepted this socket. A tunnel can be USB, wireless ADB
    // or another local forward, so only the separate LAN listener is named.
    pub fn session_open(&self, role: ClientRole, lan: bool) -> LiveSession {
        if let Some(id) = &self.identity_scope {
            let mut activity = self.activity.lock();
            let row = activity.entry(id.clone()).or_default();
            *row.count_mut(role) += 1;
            row.lan += usize::from(lan);
            row.last_ms = now_epoch_ms();
        }
        LiveSession {
            state: self.clone(),
            role,
            lan,
        }
    }
    pub fn record_request(&self) {
        if let Some(id) = &self.identity_scope
            && let Some(row) = self.activity.lock().get_mut(id)
        {
            row.last_ms = now_epoch_ms();
        }
    }

    /// Message reads require the exact live Readonly leaf, even if an old MCP
    /// session survives a policy edit or renewal on the same display scope.
    pub(crate) fn shared_policy(&self, pin: &[u8; 48]) -> Option<IdentityPolicy> {
        let id = self.identity_scope.as_deref()?;
        if !self.has_manager() || !self.paths.pki_dir.join("authority.json").is_file() {
            return None;
        }
        let clients = AllowedClients::load(&self.paths.allowed_clients_path).ok()?;
        let leaf = clients.find_by_sha384(pin)?;
        (leaf.role == ClientRole::Readonly
            && leaf.scope() == id
            && !leaf.policy.shared_threads.is_empty())
        .then(|| leaf.policy.clone())
    }

    pub(crate) fn identity_policy(&self) -> Result<IdentityPolicy> {
        if self.identity_scope.is_none() {
            return Ok(IdentityPolicy::default());
        }
        let entry = self.identity_entry()?;
        match &self.temporary_apps {
            Some(apps) => apps.policy(self, &entry),
            None => Ok(entry.policy),
        }
    }

    pub(crate) fn identity_entry(&self) -> Result<AllowedClientEntry> {
        let id = self.identity_scope.as_deref().context("AGENT_INACTIVE")?;
        let clients = AllowedClients::load(&self.paths.allowed_clients_path)
            .map_err(|_| anyhow::anyhow!("AGENT_POLICY_UNAVAILABLE"))?;
        clients
            .clients
            .into_iter()
            .find(|c| c.scope() == id && c.role == ClientRole::Act && c.is_current())
            .context("AGENT_INACTIVE")
    }
    pub fn can_view_displays(&self) -> bool {
        !self.is_identity_scoped()
            || self
                .identity_policy()
                .is_ok_and(|p| p.display() != phone_mcp_core::config::DisplayAccess::Off)
    }
    pub fn has_app_limits(&self) -> bool {
        !self
            .identity_policy()
            .is_ok_and(|p| p.packages.is_none() && p.permissions.is_none())
    }
    pub fn check_app(&self, pkg: &str) -> Result<()> {
        if let Some(apps) = &self.temporary_apps {
            apps.bind(pkg);
        }
        ensure!(
            self.identity_policy()?.allows(pkg) && !self.phone_holds_app(pkg),
            "APP_NOT_ALLOWED"
        );
        Ok(())
    }
    pub fn check_window_apps(&self, w: &DeviceWindowState) -> Result<()> {
        if let Some(apps) = &self.temporary_apps {
            apps.bind(&w.foreground_pkg);
        }
        let policy = self.identity_policy()?;
        let allowed = |pkg: &str| policy.allows(pkg) && !self.phone_holds_app(pkg);
        ensure!(
            allowed(&w.foreground_pkg)
                && w.visible_windows
                    .iter()
                    .filter(|v| v.display_id == w.display_id && v.is_on_screen)
                    .all(|v| allowed(&v.package)
                        && (v.package == w.foreground_pkg || !self.temporary_app(&v.package))),
            "APP_NOT_ALLOWED"
        );
        Ok(())
    }

    pub fn identity_inventory(
        &self,
        foreground: &std::collections::HashMap<u32, String>,
    ) -> Result<serde_json::Value> {
        let (mut report, clients) = crate::authority::inventory(&self.paths)?;
        report["operations"] = serde_json::Value::Array(self.approval_list());
        report["phone_approval"] = true.into();
        report["split_permissions"] = true.into();
        report["scoped_permissions"] = true.into();
        report["app_policies"] = true.into();
        report["unidentified_tap_apps"] =
            serde_json::json!(crate::actuation::SENSITIVE_RAW_TAP_PACKAGES);
        report["message_subscriptions"] = self.has_manager().into();
        report["consumer_groups"] = report["message_subscriptions"].clone();
        report["subscription_catalog"] = report["message_subscriptions"].clone();
        report["chat_access"] = report["message_subscriptions"].clone();
        report["binding_counts"] = report["message_subscriptions"].clone();
        report["conversation_sharing"] = self.has_manager().into();
        report["resolved_groups"] = self.has_manager().into();
        report["grant_management"] = report["message_subscriptions"].clone();
        report["approval_history"] = self.has_manager().into();
        let displays = self.active_vds();
        if let Some(rows) = report["agents"].as_array_mut() {
            let activity = self.activity.lock();
            for row in rows {
                let Some(c) = clients.clients.iter().find(|c| row["sha384"] == c.sha384) else {
                    continue;
                };
                let scope = c.scope();
                if let Some(link) = clients.app_catalog.assignments.get(scope) {
                    let names: Vec<_> = link
                        .policies
                        .iter()
                        .map(|id| &clients.app_catalog.policies[id].title)
                        .collect();
                    let mut sources = serde_json::Map::new();
                    for (index, id) in link.policies.iter().enumerate() {
                        for pkg in clients.app_catalog.policies[id].apps.keys() {
                            sources.insert(pkg.clone(), index.into());
                        }
                    }
                    row["app_sources"] = sources.into();
                    row["app_policies"] = serde_json::json!(names);
                    row["apps_paused"] = link.paused.into();
                }
                row["policy_revision"] = c.policy.revision().to_string().into();
                if let Some(policy) = row["policy"].as_object_mut() {
                    policy.remove("revision");
                }
                row["policy"]["approval"] =
                    serde_json::json!(c.policy.approval.managed(self.has_manager()));
                row["policy"]["display_access"] = serde_json::json!(c.policy.display());
                row["policy"]["acknowledge"] = c.policy.can_ack().into();
                if let Some(pin) = row["sha384"].as_str() {
                    row["temporary_grants"] = self.temporary_grants(pin);
                }
                let entry = activity.get(scope);
                let readonly = entry.map_or(0, |r| r.readonly);
                let act = entry.map_or(0, |r| r.act);
                row["connections"] = serde_json::json!({"readonly":readonly, "act":act});
                row["online"] = (readonly + act > 0).into();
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
        let wifi = self.wifi.lock();
        report["lan_resume"] = wifi.armed().into();
        let listener = self.lan.borrow();
        report["lan"] = listener.as_ref().map(|l| l.addr.to_string()).into();
        report["lan_discovery"] = listener.as_ref().is_some_and(|l| l.discoverable()).into();
        Ok(report)
    }
}
