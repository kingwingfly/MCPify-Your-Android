//! Temporary access never changes a leaf or the policy of another caller.
use super::*;
use phone_mcp_core::{
    config::IdentityPolicy,
    permissions::{AppRules, valid_package},
    safety::is_capture_denied_package,
};
use serde_json::{Value, json};

pub(super) fn valid_actions(actions: &[Capability]) -> bool {
    use Capability::*;
    actions.len() <= 7
        && actions.contains(&Launch)
        && actions
            .iter()
            .enumerate()
            .all(|(i, a)| !actions[..i].contains(a))
        && (!actions.contains(&Submit) || actions.iter().any(|a| matches!(a, Text | Tap | Key)))
}

fn valid_reason(reason: &str) -> bool {
    !reason.trim().is_empty()
        && reason.chars().count() <= 120
        && !reason.chars().any(|c| {
            c.is_control()
                || matches!(c as u32,
            0x61c | 0x200b..=0x200f | 0x2028..=0x202e | 0x2060..=0x206f | 0xfeff)
        })
}

fn rules(actions: &[Capability]) -> AppRules {
    use Capability::*;
    let rule = |a| {
        if actions.contains(&a) {
            Rule::Auto
        } else {
            Rule::Deny
        }
    };
    AppRules {
        launch: rule(Launch),
        tap: rule(Tap),
        swipe: rule(Swipe),
        text: rule(Text),
        key: rule(Key),
        submit: rule(Submit),
        destroy: rule(Destroy),
        unidentified_tap: None,
    }
}

#[derive(Clone)]
pub(in crate::state) struct TemporaryApps {
    client: Arc<AllowedClientEntry>,
    grants: Vec<Arc<Grant>>,
    commit: ActCommit,
}

impl TemporaryApps {
    pub(super) fn matches(&self, access: &ConnectionPermit) -> bool {
        self.grants[0]
            .transport
            .ptr_eq(&Arc::downgrade(&access.usage))
    }

    // One connection can have several grants with different lifetimes.
    // Bind only deadlines actually used by this operation, including batch steps.
    pub(in crate::state) fn bind(&self, package: &str) {
        for grant in &self.grants {
            if matches!(&grant.scope, Scope::TemporaryApp(pkg, _) if pkg == package) {
                self.commit.limit(grant.until);
            }
        }
    }

    // Only the request-local state uses this projection. Manager, stream,
    // notices, Readonly, event subscriptions and subsequent sessions cannot.
    pub(in crate::state) fn policy(
        &self,
        state: &DaemonState,
        leaf: &AllowedClientEntry,
    ) -> Result<IdentityPolicy> {
        ensure!(
            *self.client == *leaf && leaf.policy.can_request_app(state.has_manager()),
            "AGENT_AUTHORIZATION_CHANGED"
        );
        let mut p = leaf.policy.clone();
        let packages = p.packages.as_mut().context("APP_NOT_ALLOWED")?;
        let permissions = p.permissions.as_mut().context("APP_NOT_ALLOWED")?;
        for grant in &self.grants {
            if !grant.live(Instant::now(), state) {
                continue;
            }
            if let Scope::TemporaryApp(pkg, actions) = &grant.scope {
                ensure!(
                    !packages.contains(pkg) && !permissions.apps.contains_key(pkg),
                    "APP_NOT_ALLOWED"
                );
                packages.push(pkg.clone());
                permissions.apps.insert(pkg.clone(), rules(actions));
                p.display_access = Some(DisplayAccess::Control);
            }
        }
        Ok(p)
    }
}

fn session(id: Option<&[u8]>) -> Result<Session> {
    Ok(Session::Mcp(sha384(
        id.filter(|s| !s.is_empty())
            .context("MISSING_MCP_SESSION")?,
    )))
}

impl ConnectionPermit {
    fn temporary_grants(
        &self,
        state: &DaemonState,
        client: &AllowedClientEntry,
        session: Session,
    ) -> Vec<Arc<Grant>> {
        let transport = Arc::downgrade(&self.usage);
        let now = Instant::now();
        state
            .approvals
            .grants
            .lock()
            .iter()
            .filter_map(std::sync::Weak::upgrade)
            .filter(|g| {
                matches!(g.scope, Scope::TemporaryApp(..))
                    && g.transport.ptr_eq(&transport)
                    && g.session == session
                    && g.pin == client.sha384
                    && g.live(now, state)
            })
            .collect()
    }

    pub(crate) fn scope_apps(
        &self,
        state: &mut DaemonState,
        id: Option<&[u8]>,
        commit: &ActCommit,
    ) {
        state.temporary_apps = None;
        state.snapshots.scope(Default::default());
        let (Some(client), Ok(session)) = (&self.client, session(id)) else {
            return;
        };
        if !client.policy.can_request_app(state.has_manager()) {
            return;
        }
        let grants = self.temporary_grants(state, client, session);
        if grants.is_empty() {
            return;
        }
        let mut tickets = BTreeMap::new();
        for grant in &grants {
            if let Scope::TemporaryApp(pkg, _) = &grant.scope {
                tickets.insert(pkg.clone(), grant.ticket);
            }
        }
        state.snapshots.scope(tickets);
        state.temporary_apps = Some(TemporaryApps {
            client: client.clone(),
            grants,
            commit: commit.clone(),
        });
    }

    pub(crate) async fn request_app(
        &self,
        state: &DaemonState,
        id: Option<&[u8]>,
        commit: &ActCommit,
        package: String,
        actions: Vec<Capability>,
        reason: String,
    ) -> Result<Value> {
        self.check(state)?;
        let session = session(id)?;
        let client = self.client.as_ref().context("AGENT_REQUIRED")?;
        ensure!(
            client.policy.can_request_app(state.has_manager())
                && valid_package(&package)
                && !is_capture_denied_package(&package)
                && !client.policy.allows(&package),
            "APP_NOT_REQUESTABLE"
        );
        ensure!(
            valid_actions(&actions) && valid_reason(&reason),
            "INVALID_APP_REQUEST"
        );
        // No PackageManager or foreground probe before the owner decides.
        let quick_allow = package.len() <= 40
            && actions.iter().all(|a| {
                matches!(
                    a,
                    Capability::Launch | Capability::Tap | Capability::Swipe | Capability::Destroy
                )
            });
        self.session(
            state,
            session,
            Scope::TemporaryApp(package.clone(), actions.clone()),
            Operation::AppAccess {
                package: package.clone(),
                actions,
                reason,
                quick_allow,
            },
            commit,
            true,
        )
        .await?;
        commit.run(|| {
            self.check(state)?;
            let grants = self.temporary_grants(state, client, session);
            for grant in grants {
                if let Scope::TemporaryApp(pkg, selected) = &grant.scope && pkg == &package {
                    let seconds = grant.until.map(|t|t.saturating_duration_since(Instant::now()).as_secs());
                    return Ok(json!({
                        "package": pkg, "actions": selected, "scope": "this_act_session",
                        "seconds": seconds, "launched": false, "next": "manage_virtual_display",
                        "observe": "Use observe=tree_or_image on create or status with package and display_id on this Act session."
                    }));
                }
            }
            anyhow::bail!("APPROVAL_EXPIRED")
        })
    }
}

impl DaemonState {
    pub(crate) fn temporary_app(&self, pkg: &str) -> bool {
        self.temporary_apps.as_ref().is_some_and(|apps| {
            apps.grants.iter().any(|g| {
                matches!(&g.scope,Scope::TemporaryApp(p,_) if p == pkg)
                    && g.live(Instant::now(), self)
            })
        })
    }
}
