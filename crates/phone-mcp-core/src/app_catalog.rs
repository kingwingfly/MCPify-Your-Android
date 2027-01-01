//! Owner-only application policies. The two certificate leaves cache the
//! effective rules. They must agree with the same catalog on disk.
use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    config::{AllowedClientEntry, DisplayAccess},
    permissions::{AppRules, valid_package},
    safety::is_self_package,
    types::ClientRole,
};

pub type Apps = BTreeMap<String, AppRules>;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppPolicy {
    pub title: String,
    pub apps: Apps,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Assignment {
    pub policies: BTreeSet<String>,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_unlisted: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppCatalog {
    pub version: u64,
    pub policies: BTreeMap<String, AppPolicy>,
    // Stable enrollment scope, never the display name or rotating Act leaf.
    pub assignments: BTreeMap<String, Assignment>,
}

pub fn access(apps: &Apps) -> DisplayAccess {
    if apps.is_empty() {
        DisplayAccess::Off
    } else if apps.values().all(|r| r.view_only()) {
        DisplayAccess::View
    } else {
        DisplayAccess::Control
    }
}

impl AppCatalog {
    pub fn is_empty(&self) -> bool {
        self.version == 0 && self.policies.is_empty() && self.assignments.is_empty()
    }

    /// Reject overlapping sources even while paused. Resolving conflicts at
    /// resume time would make the disabled state hide an invalid assignment.
    pub fn resolve(&self, link: &Assignment) -> Result<Apps> {
        let mut apps = Apps::new();
        for id in &link.policies {
            let policy = self.policies.get(id).context("APP_POLICY_MISSING")?;
            for (pkg, rules) in &policy.apps {
                ensure!(
                    apps.insert(pkg.clone(), *rules).is_none(),
                    "APP_POLICY_OVERLAP {pkg}"
                );
            }
        }
        ensure!(apps.len() <= 64, "APP_POLICY_LIMIT");
        if link.paused {
            apps.clear();
        }
        Ok(apps)
    }

    pub fn validate(&self, clients: &[AllowedClientEntry]) -> Result<()> {
        ensure!(
            clients.iter().all(
                |c| !c.policy.can_request_app(true) || self.assignments.contains_key(c.scope())
            ),
            "APP_POLICY_MISMATCH"
        );
        if self.is_empty() {
            return Ok(());
        }
        ensure!(self.policies.len() <= 128, "APP_POLICY_LIMIT");
        let mut titles = BTreeSet::new();
        for (id, policy) in &self.policies {
            let title = &policy.title;
            ensure!(
                id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()),
                "APP_POLICY_ID"
            );
            ensure!(
                !title.is_empty()
                    && title.trim() == title
                    && title.chars().count() <= 64
                    && !title.chars().any(char::is_control)
                    && titles.insert(title.to_lowercase()),
                "APP_POLICY_TITLE"
            );
            ensure!(
                (1..=64).contains(&policy.apps.len())
                    && policy
                        .apps
                        .keys()
                        .all(|pkg| valid_package(pkg) && !is_self_package(pkg)),
                "APP_POLICY_APPS"
            );
        }
        let mut matched = 0;
        for leaf in clients {
            if let Some(link) = self.assignments.get(leaf.scope()) {
                let apps = self.resolve(link)?;
                let p = &leaf.policy;
                ensure!(
                    p.display_access == Some(access(&apps))
                        && p.permissions.as_ref().is_some_and(|r| r.apps == apps
                            && r.ask_unlisted == (link.ask_unlisted && !link.paused))
                        && p.packages
                            .as_ref()
                            .is_some_and(|list| list.iter().eq(apps.keys())),
                    "APP_POLICY_MISMATCH"
                );
                matched += usize::from(leaf.role == ClientRole::Act);
            }
        }
        ensure!(
            matched == self.assignments.len(),
            "APP_POLICY_IDENTITY_MISSING"
        );
        Ok(())
    }
}
