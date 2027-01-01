//! Verified Manager only. A catalog and both effective certificate leaves
//! are published with a single rename under the same lock as renewal/revocation.
use std::collections::BTreeSet;
use std::fs::File;

use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    app_catalog::{AppPolicy, Apps, Assignment, access},
    config::{
        AgentApproval, AllowedClientEntry, AllowedClients, DisplayAccess, IdentityPolicy, ModePaths,
    },
    permissions::{AppRules, Permissions, Rule},
    pqc::{hex_encode, parse_sha384_hex, random_bytes, sha384_hex},
    types::ClientRole,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::authority::PkiLock;

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    List {},
    Preview {
        revision: String,
        change: Change,
    },
    Commit {
        revision: String,
        change: Change,
        review: String,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Create {
        title: String,
        apps: Apps,
        sha384: Option<String>,
    },
    Edit {
        id: String,
        title: String,
        apps: Apps,
    },
    Copy {
        id: String,
        title: String,
        sha384: Option<String>,
    },
    Delete {
        id: String,
    },
    Assign {
        sha384: String,
        policies: BTreeSet<String>,
        paused: bool,
        #[serde(default)]
        ask_unlisted: bool,
    },
}

fn new_id() -> Result<String> {
    Ok(hex_encode(&*random_bytes::<16>()?))
}

fn revision(clients: &AllowedClients) -> Result<String> {
    Ok(sha384_hex(&serde_json::to_vec(clients)?))
}

fn project(old: &IdentityPolicy, apps: Apps, ask_unlisted: bool) -> Result<IdentityPolicy> {
    let level = access(&apps);
    let mut p = old.clone();
    let mut rules = p.permissions.take().unwrap_or_else(|| {
        let mut r = Permissions::closed();
        if !old.shared_threads.is_empty() {
            r.message_packages = old.packages.clone();
        }
        if old.can_ack() {
            r.progress = old.progress_rule("");
        }
        r
    });
    if level == DisplayAccess::Off {
        rules.viewer = DisplayAccess::Off;
    } else if level == DisplayAccess::View && rules.viewer == DisplayAccess::Control {
        rules.viewer = DisplayAccess::View;
    }
    rules.viewer_destroy &= rules.viewer == DisplayAccess::Control;
    let ack = rules.progress != Rule::Deny || rules.bindings.values().any(|r| *r != Rule::Deny);
    p.acknowledge = Some(ack);
    rules.ask_unlisted = ask_unlisted;
    p.approval = if ask_unlisted || ack || level == DisplayAccess::Control {
        AgentApproval::Phone
    } else {
        AgentApproval::ReadOnly
    };
    p.display_access = Some(level);
    p.packages = Some(apps.keys().cloned().collect());
    rules.apps = apps;
    p.permissions = Some(rules);
    p.revision = Some(old.revision().checked_add(1).context("POLICY_CHANGED")?);
    p.validate()?;
    Ok(p)
}

fn publish_pair(clients: &mut AllowedClients, scope: &str, policy: &IdentityPolicy) {
    for leaf in clients.clients.iter_mut().filter(|c| c.scope() == scope) {
        leaf.policy.clone_from(policy);
    }
}

// Seed each existing, explicitly configured Manager list separately. Never
// infer sharing from identical rules or turn a wildcard into a named grant.
pub(crate) fn initialize(paths: &ModePaths) -> Result<()> {
    let dir = File::open(&paths.pki_dir)?;
    let _lock = PkiLock::acquire(&dir)?;
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let mut changed = false;
    for leaf in clients
        .clients
        .clone()
        .into_iter()
        .filter(|c| c.role == ClientRole::Act)
    {
        let scope = leaf.scope();
        let p = &leaf.policy;
        let Some(perms) = &p.permissions else {
            continue;
        };
        let cat = &mut clients.app_catalog;
        if cat.assignments.contains_key(scope)
            || (p.packages.as_ref().is_some_and(Vec::is_empty) && p.display() == DisplayAccess::Off)
        {
            continue;
        }
        let mut link = Assignment::default();
        let apps: Apps = p
            .packages
            .iter()
            .flatten()
            .chain(perms.apps.keys())
            .map(|pkg| {
                (
                    pkg.clone(),
                    if p.display() == DisplayAccess::View {
                        AppRules::uniform(Rule::Deny)
                    } else if p.display() == DisplayAccess::Off {
                        perms
                            .apps
                            .get(pkg)
                            .copied()
                            .unwrap_or(AppRules::uniform(Rule::Deny))
                    } else {
                        p.rules(true, pkg)
                    },
                )
            })
            .collect();
        if !apps.is_empty() {
            let id = new_id()?;
            let mut title = leaf.label.clone();
            if cat
                .policies
                .values()
                .any(|s| s.title.eq_ignore_ascii_case(&title))
            {
                title = format!("{title} · {}", &id[..8]);
            }
            ensure!(
                cat.policies
                    .insert(id.clone(), AppPolicy { title, apps })
                    .is_none(),
                "APP_POLICY_ID"
            );
            link.policies.insert(id);
            link.paused = p.display() == DisplayAccess::Off;
        }
        let next = project(p, cat.resolve(&link)?, false)?;
        cat.assignments.insert(scope.to_string(), link);
        publish_pair(&mut clients, scope, &next);
        changed = true;
    }
    if changed {
        clients.save(&paths.allowed_clients_path)?;
    }
    Ok(())
}

fn list(clients: &AllowedClients) -> Result<Value> {
    let cat = &clients.app_catalog;
    let rows: Vec<_> = clients
        .clients
        .iter()
        .filter(|c| c.role == ClientRole::Act)
        .map(|c| {
            let link = cat.assignments.get(c.scope()).cloned().unwrap_or_default();
            json!({"name":c.label,"sha384":c.sha384,"policies":link.policies,"paused":link.paused, "ask_unlisted": link.ask_unlisted,
            "current":c.is_current(),"policy_revision":c.policy.revision().to_string()})
        })
        .collect();
    Ok(json!({"revision":revision(clients)?,"policies":cat.policies,"identities":rows}))
}

fn exact(clients: &[AllowedClientEntry], pin: &str) -> Result<String> {
    parse_sha384_hex(pin)?;
    Ok(clients
        .iter()
        .find(|c| c.role == ClientRole::Act && c.sha384 == pin && c.is_current())
        .context("AGENT_INACTIVE")?
        .scope()
        .to_string())
}

fn effective(p: &IdentityPolicy) -> Apps {
    p.packages
        .iter()
        .flatten()
        .map(|pkg| (pkg.clone(), p.rules(true, pkg)))
        .collect()
}

fn plan(clients: &mut AllowedClients, change: Change) -> Result<Value> {
    let cat = &mut clients.app_catalog;
    let mut touched = BTreeSet::new();
    let mut before = None;
    let mut after = None;
    match change {
        Change::Assign {
            sha384,
            policies,
            paused,
            ask_unlisted,
        } => {
            let scope = exact(&clients.clients, &sha384)?;
            let link = Assignment {
                policies,
                paused,
                ask_unlisted,
            };
            ensure!(
                cat.assignments.get(&scope) != Some(&link),
                "APP_POLICY_UNCHANGED"
            );
            cat.assignments.insert(scope.clone(), link);
            touched.insert(scope);
        }
        Change::Edit { id, title, apps } => {
            let policy = cat.policies.get_mut(&id).context("APP_POLICY_MISSING")?;
            ensure!(
                title != policy.title || apps != policy.apps,
                "APP_POLICY_UNCHANGED"
            );
            before = Some(std::mem::replace(&mut policy.apps, apps));
            after = Some(policy.apps.clone());
            policy.title = title;
            for (scope, link) in &cat.assignments {
                if link.policies.contains(&id) {
                    touched.insert(scope.clone());
                }
            }
        }
        Change::Delete { id } => {
            ensure!(
                !cat.assignments
                    .values()
                    .any(|link| link.policies.contains(&id)),
                "APP_POLICY_IN_USE"
            );
            before = Some(cat.policies.remove(&id).context("APP_POLICY_MISSING")?.apps);
            after = Some(Apps::new());
        }
        other => {
            let (title, apps, pin, replace) = match other {
                Change::Create {
                    title,
                    apps,
                    sha384,
                } => (title, apps, sha384, None),
                Change::Copy { id, title, sha384 } => {
                    let source = cat.policies.get(&id).context("APP_POLICY_MISSING")?;
                    (title, source.apps.clone(), sha384, Some(id))
                }
                _ => unreachable!(),
            };
            let fork = pin.is_some() && replace.is_some();
            let id = new_id()?;
            if let Some(pin) = pin {
                let scope = exact(&clients.clients, &pin)?;
                let link = cat.assignments.entry(scope.clone()).or_default();
                if let Some(original) = replace {
                    ensure!(link.policies.remove(&original), "APP_POLICY_NOT_LINKED");
                }
                link.policies.insert(id.clone());
                touched.insert(scope);
            }
            if !fork {
                before = Some(Apps::new());
                after = Some(apps.clone());
            }
            ensure!(
                cat.policies.insert(id, AppPolicy { title, apps }).is_none(),
                "APP_POLICY_ID"
            );
        }
    }
    cat.version = cat.version.checked_add(1).context("APP_POLICY_LIMIT")?;
    let mut affected = Vec::new();
    for scope in touched {
        let leaf = clients
            .clients
            .iter()
            .find(|c| c.role == ClientRole::Act && c.scope() == scope)
            .context("AGENT_INACTIVE")?;
        let cat = &clients.app_catalog;
        let link = &cat.assignments[&scope];
        let apps = cat
            .resolve(link)
            .map_err(|err| anyhow::anyhow!("{err} · {}", leaf.label))?;
        let old = &leaf.policy;
        if before.is_none() {
            before = Some(effective(old));
            after = Some(apps.clone());
        }
        let next = project(old, apps, link.ask_unlisted && !link.paused)?;
        affected.push(
            json!({"name":leaf.label,"was":old.display(),"now":next.display(),
            "viewer_was":old.viewer_access(),"viewer_now":next.viewer_access(),"paused":link.paused,
            "ask_unlisted":link.ask_unlisted, "was_ask_unlisted":old.can_request_app(true),
            "was_unrestricted":old.packages.is_none() && old.display()!=DisplayAccess::Off}),
        );
        publish_pair(clients, &scope, &next);
    }
    clients.app_catalog.validate(&clients.clients)?;
    ensure!(
        serde_json::to_vec(&clients.app_catalog)?.len() <= 512 * 1024,
        "APP_POLICY_LIMIT"
    );
    Ok(json!({"affected":affected,"before":before,"after":after}))
}

pub(crate) fn manage(paths: &ModePaths, payload: Value) -> Result<Value> {
    let request: Request = serde_json::from_value(payload)?;
    let dir = File::open(&paths.pki_dir)?;
    let _lock = PkiLock::acquire(&dir).context("APP_POLICY_BUSY")?;
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let (rev, change, review) = match request {
        Request::List {} => return list(&clients),
        Request::Preview { revision, change } => (revision, change, None),
        Request::Commit {
            revision,
            change,
            review,
        } => (revision, change, Some(review)),
    };
    ensure!(revision(&clients)? == rev, "POLICY_CHANGED");
    let digest = sha384_hex(&serde_json::to_vec(&(rev, &change))?);
    let mut impact = plan(&mut clients, change)?;
    if let Some(token) = review {
        ensure!(digest == token, "POLICY_CHANGED");
        clients.save(&paths.allowed_clients_path)?;
        return list(&clients);
    }
    impact["review"] = digest.into();
    Ok(impact)
}

#[cfg(test)]
mod tests;
