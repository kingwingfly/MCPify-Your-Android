//! Manager-only policy writes. The storage actor owns the retained chat
//! snapshot and subscription ledger. The existing PKI lock protects the pair.
use super::*;
use phone_mcp_core::config::AgentApproval;
use std::collections::HashSet;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Edit {
    name: String,
    sha384: String,
    policy_revision: String,
    policy: Option<IdentityPolicy>,
    chats: Option<ChatDelta>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChatDelta {
    add: Vec<String>,
    remove: Vec<String>,
}

impl Request {
    pub(crate) fn policy(paths: &ModePaths, payload: Value) -> Result<Self> {
        if let Some(p) = payload.get("policy") {
            // The general permission editor saves all settings. Omitting a
            // field must never clear grants or silently remove an app limit.
            ensure!(
                [
                    "approval",
                    "display_access",
                    "auto_renew",
                    "acknowledge",
                    "packages",
                    "shared_threads"
                ]
                .iter()
                .all(|key| p.get(key).is_some())
                    && p.get("revision").is_none()
                    && p.get("permissions")
                        .is_none_or(|v| v.get("message_packages").is_some()),
                "INCOMPLETE_POLICY"
            );
        }
        let edit: Edit = serde_json::from_value(payload)?;
        ensure!(
            edit.policy.is_some() != edit.chats.is_some(),
            "INVALID_POLICY"
        );
        Ok(Self {
            paths: paths.clone(),
            pin: None,
            expected: None,
            action: Action::Policy(Box::new(edit)),
        })
    }
}

impl StorageActor {
    pub(super) fn apply_policy_locked(
        &self,
        paths: &ModePaths,
        clients: &mut AllowedClients,
        edit: Edit,
    ) -> Result<()> {
        let current = &clients
            .find_by_sha384(&parse_sha384_hex(&edit.sha384)?)
            .filter(|leaf| leaf.role == ClientRole::Act && leaf.label == edit.name)
            .context("AGENT_INACTIVE")?
            .policy;
        let revision = current.revision();
        ensure!(
            edit.policy_revision == revision.to_string(),
            "POLICY_CHANGED"
        );
        let policy = match (edit.policy, edit.chats) {
            (Some(mut policy), None) => {
                ensure!(
                    policy.display_access.is_some()
                        && policy.acknowledge.is_some()
                        && policy.approval != AgentApproval::Client,
                    "INCOMPLETE_POLICY"
                );
                ensure!(
                    current.permissions.is_none() || policy.permissions.is_some(),
                    "INCOMPLETE_POLICY"
                );
                ensure!(
                    policy.shared_threads.len() == current.shared_threads.len()
                        && policy
                            .shared_threads
                            .iter()
                            .all(|id| current.shared_threads.contains(id)),
                    "MANAGE_MEMBERSHIPS"
                );
                // Applications are changed only through the reviewed catalog. A
                // viewer, renewal or message edit cannot install inline rules.
                ensure!(
                    policy.permissions.as_ref().is_some_and(|p| p.ask_unlisted)
                        == current.permissions.as_ref().is_some_and(|p| p.ask_unlisted),
                    "MANAGE_APP_POLICIES"
                );
                let unchanged = policy.packages == current.packages
                    && policy.display() == current.display()
                    && policy.permissions.as_ref().map(|p| &p.apps)
                        == current.permissions.as_ref().map(|p| &p.apps);
                let closing = current.permissions.is_none()
                    && policy.packages.as_ref().is_some_and(Vec::is_empty)
                    && policy.display() == phone_mcp_core::config::DisplayAccess::Off
                    && policy
                        .permissions
                        .as_ref()
                        .is_some_and(|p| p.apps.is_empty());
                ensure!(unchanged || closing, "MANAGE_APP_POLICIES");
                if let Some(rules) = &mut policy.permissions {
                    ensure!(
                        rules.progress == phone_mcp_core::permissions::Rule::Deny,
                        "MANAGE_MEMBERSHIPS"
                    );
                    let ledger = self.ledger()?;
                    let scope = clients
                        .find_by_sha384(&parse_sha384_hex(&edit.sha384)?)
                        .context("AGENT_INACTIVE")?
                        .scope();
                    let live = |id: &String| {
                        ledger
                            .bindings
                            .get(scope)
                            .is_some_and(|entries| entries.values().any(|s| &s.binding_id == id))
                    };
                    for (id, rule) in &rules.bindings {
                        ensure!(
                            live(id)
                                || current
                                    .permissions
                                    .as_ref()
                                    .is_some_and(|old| old.bindings.get(id) == Some(rule)),
                            "SUBSCRIPTION_UNAVAILABLE"
                        );
                    }
                    // A deleted binding can still be in an older policy. Drop
                    // its unchanged override, never transfer it to a new ID.
                    let count = rules.bindings.len();
                    rules.bindings.retain(|id, _| live(id));
                    if rules.bindings.len() != count {
                        use phone_mcp_core::permissions::Rule;
                        policy.acknowledge = Some(
                            rules.progress != Rule::Deny
                                || rules.bindings.values().any(|r| *r != Rule::Deny),
                        );
                    }
                }
                policy
            }
            (None, Some(chats)) => {
                let remove = chats.remove.iter().collect::<HashSet<_>>();
                ensure!(
                    chats.add.is_empty() && !remove.is_empty(),
                    "MANAGE_MEMBERSHIPS"
                );
                ensure!(
                    remove.len() == chats.remove.len()
                        && remove.iter().all(|id| current.shared_threads.contains(id)),
                    "POLICY_CHANGED"
                );
                let scope = clients
                    .find_by_sha384(&parse_sha384_hex(&edit.sha384)?)
                    .context("AGENT_INACTIVE")?
                    .scope();
                let mut ledger = self.ledger()?;
                let mut touched = HashSet::new();
                if let Some(entries) = ledger.bindings.get_mut(scope) {
                    for m in entries.values_mut() {
                        let before = m.floors.len();
                        m.floors.retain(|key, _| !remove.contains(key));
                        if before != m.floors.len() {
                            let g = ledger
                                .groups
                                .get_mut(&m.group_id)
                                .context("SUBSCRIPTION_CHANGED")?;
                            g.revision = super::revision()?;
                            m.epoch = super::revision()?;
                            touched.insert(g.definition_id.clone());
                        }
                    }
                }
                for id in touched {
                    ledger.touch(&id)?;
                }
                let mut policy = current.clone();
                policy.shared_threads.retain(|id| !remove.contains(id));
                if policy.shared_threads.is_empty() {
                    policy.acknowledge = Some(false);
                    if let Some(rules) = &mut policy.permissions {
                        rules.progress = phone_mcp_core::permissions::Rule::Deny;
                        for rule in rules.bindings.values_mut() {
                            *rule = phone_mcp_core::permissions::Rule::Deny;
                        }
                    }
                }
                // Removing the capability in the actor first is fail-closed:
                // even an interrupted policy write cannot restore this source
                // through a subsequent grant on another membership.
                policy.validate()?;
                save(&self.disk, &self.seal_ledger(&ledger)?)?;
                self.claims.sweep(&ledger, clients);
                crate::authority::save_policy_locked(
                    paths,
                    clients,
                    &edit.name,
                    &edit.sha384,
                    revision,
                    policy,
                )?;
                return Ok(());
            }
            _ => bail!("INVALID_POLICY"),
        };
        policy.validate()?;
        crate::authority::save_policy_locked(
            paths,
            clients,
            &edit.name,
            &edit.sha384,
            revision,
            policy,
        )
    }
}

// The previous queue was scoped to a single enrollment. An old table is
// exclusively a marker for a one-time reset, never a source of permissions.
pub(crate) fn discard_legacy_grants(paths: &ModePaths) -> Result<bool> {
    if !paths.db_path.try_exists()? || !paths.allowed_clients_path.try_exists()? {
        return Ok(false);
    }
    let db =
        Connection::open_with_flags(&paths.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    if !db.table_exists(None, "subscription_state")? {
        return Ok(false);
    }
    let dir = File::open(&paths.pki_dir)?;
    let _lock = crate::authority::PkiLock::acquire(&dir)?;
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let mut changed = false;
    for leaf in &mut clients.clients {
        let p = &mut leaf.policy;
        if p.shared_threads.is_empty()
            && !p.can_ack()
            && p.permissions.as_ref().is_none_or(|r| r.bindings.is_empty())
        {
            continue;
        }
        p.shared_threads.clear();
        p.acknowledge = Some(false);
        if let Some(rules) = &mut p.permissions {
            rules.progress = phone_mcp_core::permissions::Rule::Deny;
            rules.bindings.clear();
        }
        p.revision = Some(
            p.revision()
                .checked_add(1)
                .context("policy revision exhausted")?,
        );
        p.validate()?;
        changed = true;
    }
    if changed {
        clients.save(&paths.allowed_clients_path)?;
    }
    Ok(true)
}

impl StorageActor {
    // The policy file only supplies an upper bound. The encrypted membership
    // with its exact source set is always required as well. Publish additions
    // in the actor last and removals first. The PKI lock and the actor turn
    // exclude other edits until both stores have been updated.
    pub(super) fn publish_membership(
        &self,
        ledger: &mut Ledger,
        paths: &ModePaths,
        clients: &AllowedClients,
        grant: Option<(&str, String, BindOptions)>,
    ) -> Result<AllowedClients> {
        use phone_mcp_core::{
            config::DisplayAccess,
            permissions::{Permissions, Rule},
        };
        ledger.prune_members(clients);
        let mut updated = clients.clone();
        let mut changed = false;
        for leaf in &mut updated.clients {
            let entries = ledger.bindings.get(leaf.scope());
            let grant = grant
                .as_ref()
                .filter(|(scope, _, _)| *scope == leaf.scope());
            let mut p = leaf.policy.clone();
            if grant.is_none() && p.permissions.as_ref().is_none_or(|r| r.bindings.is_empty()) {
                continue;
            }
            let display = p.display();
            let mut rules = p.permissions.clone().unwrap_or_else(|| {
                let mut r = Permissions::closed();
                if !p.shared_threads.is_empty() {
                    r.message_packages = p.packages.clone();
                }
                r.viewer = p.viewer_access();
                r.viewer_destroy = p.can_control();
                for pkg in p.packages.iter().flatten() {
                    r.apps.insert(pkg.clone(), p.rules(true, pkg));
                }
                r
            });
            rules
                .bindings
                .retain(|key, _| entries.is_some_and(|e| e.values().any(|m| &m.binding_id == key)));
            p.shared_threads.retain(|id| {
                entries.is_some_and(|e| e.values().any(|m| m.floors.contains_key(id)))
            });
            if let Some((_, id, options)) = grant {
                for key in &options.threads {
                    if !p.shared_threads.contains(key) {
                        p.shared_threads.push(key.clone());
                    }
                }
                rules.bindings.insert(id.clone(), options.rule);
            }
            rules.progress = Rule::Deny;
            for m in entries.into_iter().flat_map(|e| e.values()) {
                if m.floors.is_empty() {
                    rules.bindings.insert(m.binding_id.clone(), Rule::Deny);
                }
            }
            p.display_access = Some(display);
            let ack = rules.bindings.values().any(|r| *r != Rule::Deny);
            p.approval = if display == DisplayAccess::Control || ack || rules.ask_unlisted {
                AgentApproval::Phone
            } else {
                AgentApproval::ReadOnly
            };
            p.acknowledge = Some(ack);
            p.permissions = Some(rules);
            if p != leaf.policy {
                p.revision = Some(
                    p.revision()
                        .checked_add(1)
                        .context("policy revision exhausted")?,
                );
                p.validate()?;
                leaf.policy = p;
                changed = true;
            }
        }
        let sealed = self.seal_ledger(ledger)?;
        if changed && grant.is_some() {
            let tx = self.disk.unchecked_transaction()?;
            save(&tx, &sealed)?;
            updated.save(&paths.allowed_clients_path)?;
            tx.commit()?;
        } else {
            save(&self.disk, &sealed)?;
            if changed {
                updated.save(&paths.allowed_clients_path)?;
            }
        }
        self.claims.sweep(ledger, &updated);
        Ok(updated)
    }
}
