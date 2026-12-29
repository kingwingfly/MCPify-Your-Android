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
    subscription: Option<Source>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Source {
    definition_id: String,
    revision: String,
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
                if let Some(rules) = &mut policy.permissions {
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
                let mut policy = current.clone();
                let remove = chats.remove.iter().collect::<HashSet<_>>();
                ensure!(
                    !chats.add.is_empty() || !remove.is_empty(),
                    "EMPTY_GRANT_CHANGE"
                );
                ensure!(
                    remove.len() == chats.remove.len()
                        && chats
                            .remove
                            .iter()
                            .all(|id| current.shared_threads.contains(id))
                        && chats
                            .add
                            .iter()
                            .all(|id| !current.shared_threads.contains(id)),
                    "POLICY_CHANGED"
                );
                policy.shared_threads.retain(|id| !remove.contains(id));
                policy.shared_threads.extend(chats.add.iter().cloned());
                // Legacy unsplit policies must not acquire acknowledgement on
                // their first grant. Revoking the last chat turns it off.
                policy.acknowledge = Some(current.can_ack() && !policy.shared_threads.is_empty());
                if policy.shared_threads.is_empty()
                    && let Some(perms) = &mut policy.permissions
                {
                    perms.progress = phone_mcp_core::permissions::Rule::Deny;
                    perms.bindings.clear();
                    perms.message_packages = None;
                }
                if let Some(source) = chats.subscription {
                    ensure!(remove.is_empty(), "BINDING_ADD_ONLY");
                    self.ledger()?.check_sources(
                        &source.definition_id,
                        &source.revision,
                        &chats.add,
                    )?;
                }
                policy
            }
            _ => bail!("INVALID_POLICY"),
        };
        policy.validate()?;
        for grant in &policy.shared_threads {
            if !current.shared_threads.contains(grant) {
                ensure!(
                    self.available_thread(grant, &policy)?.is_some(),
                    "SOURCE_UNAVAILABLE"
                );
            }
        }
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
