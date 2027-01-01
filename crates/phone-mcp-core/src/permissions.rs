//! Phone policy. The desktop can describe these decisions but cannot issue them.
use crate::{
    config::{AgentApproval, DisplayAccess, IdentityPolicy},
    types::BindingId,
};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Rule {
    Deny,
    Once,
    Session,
    Auto,
}

impl Rule {
    /// The stricter of two requirements on a single operation wins.
    pub fn intersect(self, other: Self) -> Self {
        use Rule::*;
        match (self, other) {
            (Deny, _) | (_, Deny) => Deny,
            (Once, _) | (_, Once) => Once,
            (Session, _) | (_, Session) => Session,
            _ => Auto,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Launch,
    Tap,
    Swipe,
    Text,
    Key,
    Submit,
    Destroy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppRules {
    pub launch: Rule,
    pub tap: Rule,
    /// Additional constraint for unidentified coordinate taps in protected apps.
    /// Omitted by older Managers and general presets. Never infer Auto from Tap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unidentified_tap: Option<Rule>,
    pub swipe: Rule,
    pub text: Rule,
    pub key: Rule,
    pub submit: Rule,
    pub destroy: Rule,
}
impl AppRules {
    pub fn unidentified_tap_rule(self) -> Rule {
        self.tap
            .intersect(self.unidentified_tap.unwrap_or(Rule::Once))
    }

    pub fn view_only(self) -> bool {
        Self {
            unidentified_tap: None,
            ..self
        } == Self::uniform(Rule::Deny)
    }

    /// A help request must be about an app the identity can operate.
    pub fn allows_help(self) -> bool {
        [self.launch, self.tap, self.swipe, self.key, self.text]
            .into_iter()
            .any(|rule| rule != Rule::Deny)
    }

    pub fn uniform(rule: Rule) -> Self {
        Self {
            launch: rule,
            tap: rule,
            unidentified_tap: None,
            swipe: rule,
            text: rule,
            key: rule,
            submit: rule,
            destroy: rule,
        }
    }
    pub fn rule(self, action: Action) -> Rule {
        match action {
            Action::Launch => self.launch,
            Action::Tap => self.tap,
            Action::Swipe => self.swipe,
            Action::Text => self.text,
            Action::Key => self.key,
            Action::Submit => self.submit,
            Action::Destroy => self.destroy,
        }
    }
}

/// Kept optional in IdentityPolicy so a partial update cannot widen a migrated
/// grant. Explicit rules are complete. Never infer a grant from a missing key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Permissions {
    pub apps: BTreeMap<String, AppRules>,
    // Per identity, independent of any shared policy. Never implies access.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_unlisted: bool,
    pub progress: Rule,
    pub bindings: BTreeMap<String, Rule>,
    pub viewer: DisplayAccess,
    pub viewer_destroy: bool,
    /// A snapshot of the old shared package limit, independent of display edits.
    pub message_packages: Option<Vec<String>>,
}
impl Permissions {
    pub fn closed() -> Self {
        Self {
            apps: BTreeMap::new(),
            ask_unlisted: false,
            progress: Rule::Deny,
            bindings: BTreeMap::new(),
            viewer: DisplayAccess::Off,
            viewer_destroy: false,
            message_packages: None,
        }
    }
    pub fn validate(&self, policy: &IdentityPolicy) -> Result<()> {
        ensure!(
            !self.ask_unlisted
                || (policy.approval == AgentApproval::Phone && policy.packages.is_some()),
            "invalid temporary app access setting"
        );
        ensure!(
            self.apps.len() <= 64
                && self.apps.keys().all(|pkg| valid_package(pkg)
                    && !crate::safety::is_self_package(pkg)
                    && policy.allows(pkg)),
            "invalid application scope"
        );
        ensure!(
            self.bindings.len() <= 8
                && self
                    .bindings
                    .keys()
                    .all(|id| id.parse::<BindingId>().is_ok()),
            "invalid binding scope"
        );
        if let Some(packages) = &self.message_packages {
            ensure!(
                packages.len() <= 64 && packages.iter().all(|p| valid_package(p)),
                "invalid message scope"
            );
        }
        ensure!(
            matches!(
                policy.approval,
                AgentApproval::Phone | AgentApproval::ReadOnly
            ),
            "use explicit app rules"
        );
        ensure!(
            self.viewer == DisplayAccess::Off || policy.display() != DisplayAccess::Off,
            "viewer requires display access"
        );
        ensure!(
            self.viewer != DisplayAccess::Control || policy.can_control(),
            "viewer control requires display control"
        );
        ensure!(
            !self.viewer_destroy || self.viewer == DisplayAccess::Control,
            "viewer destruction requires control"
        );
        ensure!(
            policy.acknowledge
                == Some(
                    self.progress != Rule::Deny || self.bindings.values().any(|r| *r != Rule::Deny)
                ),
            "inconsistent progress rules"
        );
        Ok(())
    }
}
pub fn valid_package(pkg: &str) -> bool {
    pkg.len() <= 255
        && pkg.contains('.')
        && pkg.split('.').all(|part| {
            part.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
                && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        })
        && !crate::safety::is_hard_denied_package(pkg)
}
impl IdentityPolicy {
    pub fn can_request_app(&self, has_manager: bool) -> bool {
        has_manager
            && self.approval == AgentApproval::Phone
            && self.packages.is_some()
            && self
                .permissions
                .as_ref()
                .is_some_and(|rules| rules.ask_unlisted)
    }

    pub fn message_allows(&self, package: &str) -> bool {
        self.permissions.as_ref().map_or_else(
            || self.allows(package),
            |p| {
                p.message_packages
                    .as_ref()
                    .is_none_or(|list| list.iter().any(|s| s == package))
            },
        )
    }
    pub fn progress_rule(&self, id: &str) -> Rule {
        if !self.can_ack() {
            return Rule::Deny;
        }
        self.permissions.as_ref().map_or_else(
            || {
                if self.approval == AgentApproval::AllowedApps {
                    Rule::Auto
                } else {
                    Rule::Session
                }
            },
            |p| p.bindings.get(id).copied().unwrap_or(p.progress),
        )
    }
    pub fn viewer_access(&self) -> DisplayAccess {
        self.permissions.as_ref().map_or_else(
            || {
                if self.can_control() {
                    DisplayAccess::Control
                } else {
                    DisplayAccess::Off
                }
            },
            |p| p.viewer,
        )
    }
    pub fn rules(&self, has_manager: bool, pkg: &str) -> AppRules {
        if !self.can_control() || !self.allows(pkg) || crate::safety::is_capture_denied_package(pkg)
        {
            return AppRules::uniform(Rule::Deny);
        }
        if let Some(perms) = &self.permissions {
            if let Some(rules) = perms.apps.get(pkg) {
                return *rules;
            }
            // Owners can keep global scope for ordinary, phone-confirmed use.
            if self.packages.is_some() {
                return AppRules::uniform(Rule::Deny);
            }
        }
        AppRules::uniform(match self.approval.managed(has_manager) {
            AgentApproval::AllowedApps | AgentApproval::Client => Rule::Auto,
            AgentApproval::Phone => Rule::Session,
            _ => Rule::Deny,
        })
    }
    pub fn may_use(&self, has_manager: bool, action: Action) -> bool {
        self.can_control()
            && self.packages.as_ref().is_none_or(|list| {
                list.iter()
                    .any(|pkg| self.rules(has_manager, pkg).rule(action) != Rule::Deny)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const CHAT: &str = "org.example.chat";
    const CLOCK: &str = "org.example.clock";

    #[test]
    fn unidentified_tap_must_be_explicit_and_cannot_widen_tap() {
        let old = AppRules::uniform(Rule::Auto);
        let encoded = serde_json::to_value(old).unwrap();
        assert!(encoded.get("unidentified_tap").is_none());
        let mut rules = serde_json::from_value::<AppRules>(encoded).unwrap();
        assert_eq!(rules.unidentified_tap_rule(), Rule::Once);
        for rule in [Rule::Deny, Rule::Once, Rule::Session, Rule::Auto] {
            rules.unidentified_tap = Some(rule);
            assert_eq!(rules.unidentified_tap_rule(), rule);
            assert_eq!(
                AppRules {
                    tap: Rule::Deny,
                    ..rules
                }
                .unidentified_tap_rule(),
                Rule::Deny
            );
        }
        assert_eq!(
            AppRules {
                tap: Rule::Session,
                ..rules
            }
            .unidentified_tap_rule(),
            Rule::Session
        );
        assert!(
            AppRules {
                unidentified_tap: Some(Rule::Auto),
                ..AppRules::uniform(Rule::Deny)
            }
            .view_only()
        );
    }

    #[test]
    fn explicit_rules_are_bounded_and_do_not_expand_captured_chats() {
        let mut p = IdentityPolicy {
            display_access: Some(DisplayAccess::Control),
            approval: AgentApproval::Phone,
            packages: Some(vec![CHAT.into()]),
            acknowledge: Some(false),
            ..Default::default()
        };
        assert!(p.message_allows(CHAT));
        assert!(!p.message_allows(CLOCK));
        let mut scoped = Permissions::closed();
        scoped.message_packages = p.packages.clone();
        scoped.apps.insert(
            CLOCK.into(),
            AppRules {
                submit: Rule::Deny,
                destroy: Rule::Once,
                ..AppRules::uniform(Rule::Auto)
            },
        );
        p.permissions = Some(scoped);
        assert!(p.validate().is_err());
        p.packages = Some(vec![CLOCK.into()]);
        p.validate().unwrap();
        assert!(p.message_allows(CHAT) && !p.message_allows(CLOCK));
        assert!(p.allows(CLOCK) && !p.allows(CHAT));
        assert_eq!(p.rules(true, CHAT).tap, Rule::Deny);
        let clock = p.rules(true, CLOCK);
        assert_eq!(clock.tap, Rule::Auto);
        assert_eq!(clock.text.intersect(clock.submit), Rule::Deny);
        assert_eq!(clock.destroy, Rule::Once);
        assert!(!p.may_use(true, Action::Submit));
        p.packages = None;
        assert_eq!(p.rules(true, CHAT).tap, Rule::Session);
        assert_eq!(p.rules(true, "io.local.phonebridge").launch, Rule::Deny);
        p.display_access = Some(DisplayAccess::View);
        assert_eq!(p.rules(true, CLOCK).tap, Rule::Deny);
    }
    #[test]
    fn malformed_and_incomplete_scopes_are_rejected() {
        let mut p = IdentityPolicy {
            approval: AgentApproval::Phone,
            permissions: Some(Permissions::closed()),
            display_access: Some(DisplayAccess::Off),
            acknowledge: Some(false),
            ..Default::default()
        };
        p.validate().unwrap();
        let mut malformed = serde_json::to_value(&p).unwrap();
        malformed["permissions"]["apps"][CHAT] = serde_json::json!({"tap":"auto"});
        assert!(serde_json::from_value::<IdentityPolicy>(malformed).is_err());
        p.permissions.as_mut().unwrap().viewer = DisplayAccess::View;
        assert!(p.validate().is_err());
        p.permissions.as_mut().unwrap().viewer = DisplayAccess::Off;
        p.permissions
            .as_mut()
            .unwrap()
            .bindings
            .insert("daily".into(), Rule::Deny);
        assert!(p.validate().is_err());
    }
}
