//! Permission guidance for authenticated MCP clients. Decisions still come
//! from the policy gate. Never forward arguments, window titles or grant IDs.
use crate::state::{DaemonState, approval::Target};
use phone_mcp_core::{
    config::IdentityPolicy,
    permissions::{Action, Rule},
    types::RuntimeMode,
};
use rmcp::ErrorData;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Setting {
    Display,
    Apps,
    Controls,
    Launch,
    Tap,
    UnidentifiedTap,
    Swipe,
    Text,
    Key,
    Submit,
    Destroy,
    Messages,
    Progress,
    Binding,
}

pub fn enabled_actions(policy: &IdentityPolicy, mode: RuntimeMode) -> Vec<&'static str> {
    use Action::*;
    [
        (Launch, "launch"),
        (Tap, "tap"),
        (Swipe, "swipe"),
        (Text, "text"),
        (Key, "key"),
        (Submit, "submit"),
        (Destroy, "destroy"),
    ]
    .into_iter()
    .filter_map(|(a, name)| policy.may_use(mode, a).then_some(name))
    .collect()
}

pub fn manager_path(label: &str) -> String {
    let identity = if phone_mcp_core::enrollment::validate_name(label).is_ok() {
        label
    } else {
        "this identity"
    };
    format!("Prism Manager > Remote > Identities > {identity}")
}

impl Setting {
    // Use this only for a known tool omitted from this connection's inventory.
    pub fn hidden(tool: &str, policy: &IdentityPolicy) -> Option<Self> {
        Some(match tool {
            "claim_shared_messages" | "ack_shared_messages" => Self::Progress,
            "tap"
            | "swipe"
            | "read_scroll_feed"
            | "input_text"
            | "press_key"
            | "launch_app"
            | "batch"
            | "handoff"
            | "manage_virtual_display"
                if !policy.can_control() =>
            {
                Self::Display
            }
            "tap" => Self::Tap,
            "swipe" | "read_scroll_feed" => Self::Swipe,
            "input_text" => Self::Text,
            "press_key" => Self::Key,
            "launch_app" => Self::Launch,
            "batch" => Self::Controls,
            _ => return None,
        })
    }

    pub fn denied(policy: &IdentityPolicy, mode: RuntimeMode, target: Target<'_>) -> Self {
        match target {
            Target::UnidentifiedTap(pkg, ..) => {
                if policy.rules(mode, pkg).tap == Rule::Deny {
                    Self::Tap
                } else {
                    Self::UnidentifiedTap
                }
            }
            Target::App(pkg, action, submit) => {
                // An explicit submit needs both the underlying action and submit.
                if submit && policy.rules(mode, pkg).rule(action) != Rule::Deny {
                    return Self::Submit;
                }
                match action {
                    Action::Launch => Self::Launch,
                    Action::Tap => Self::Tap,
                    Action::Swipe => Self::Swipe,
                    Action::Text => Self::Text,
                    Action::Key => Self::Key,
                    Action::Submit => Self::Submit,
                    Action::Destroy => Self::Destroy,
                }
            }
            Target::Drag(pkg) => {
                let rules = policy.rules(mode, pkg);
                if rules.swipe == Rule::Deny {
                    Self::Swipe
                } else if rules.tap == Rule::Deny {
                    Self::Tap
                } else {
                    Self::UnidentifiedTap
                }
            }
            Target::Progress(_) => Self::Binding,
            Target::Pool => Self::Display,
            Target::Help(_) => Self::Controls,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Self::Display => "DISPLAY_ACCESS_DISABLED",
            Self::Apps => "APP_NOT_ALLOWED",
            Self::Messages => "SHARED_CONVERSATIONS_UNAVAILABLE",
            Self::Progress | Self::Binding => "ACK_NOT_ALLOWED",
            _ => "ACTION_NOT_ALLOWED",
        }
    }

    fn location(self) -> &'static str {
        match self {
            Self::Display | Self::Apps => "Apps & displays > App policies",
            Self::Messages => "Captured messages > Bindings",
            Self::Progress | Self::Binding => "Captured messages > Claim and confirm",
            Self::Controls => "App permissions",
            Self::Launch => "Launch & reopen",
            Self::Tap => "Tap",
            Self::UnidentifiedTap => "Unidentified tap",
            Self::Swipe => "Swipe & drag",
            Self::Text => "Type text",
            Self::Key => "Press keys",
            Self::Submit => "Send & submit",
            Self::Destroy => "Destroy display",
        }
    }

    fn path(self, identity: &str, app: &str) -> String {
        let base = manager_path(identity);
        let label = self.location();
        match self {
            Self::Display | Self::Apps | Self::Messages | Self::Progress | Self::Binding => {
                format!("{base} > {label}")
            }
            Self::Controls => {
                format!("{base} > Apps & displays > App policies > Choose apps > {app}")
            }
            _ => format!("{base} > Apps & displays > App policies > Choose apps > {app} > {label}"),
        }
    }

    pub fn error(self, state: &DaemonState, package: Option<&str>) -> ErrorData {
        let code = self.reason();
        if state.mode != RuntimeMode::Root {
            return ErrorData::invalid_request(
                format!(
                    "{code}: check the paired profile on the shell deployment. Phone approval is unavailable in shell mode."
                ),
                Some(json!({
                    "reason":code, "permission":self, "next":"stop", "auto_retry":false, "can_resume":false, "uncertain":false
                })),
            );
        }
        let Some(entry) = state.identity_entry().ok() else {
            return ErrorData::invalid_request("AGENT_AUTHORIZATION_CHANGED", None);
        };
        // Only name an explicitly listed app from the current policy. A request
        // argument or the identity of a different visible app is never echoed.
        let app = match (entry.policy.packages.as_deref(), package) {
            (Some([only]), None) => only,
            (Some(list), Some(pkg)) if list.iter().any(|p| p == pkg) => pkg,
            _ => "the app",
        };
        let path = self.path(&entry.label, app);
        ErrorData::invalid_request(
            format!(
                "{code}: the owner can review {path}. Stop here. Do not retry or use a different tool to bypass this decision."
            ),
            Some(
                json!({"reason":code,"permission":self,"manager_path":path,"next":"review_access",
                "auto_retry":false,"can_resume":false,"uncertain":false}),
            ),
        )
    }

    // A batch may only carry fixed categories, never identifiers or text.
    pub fn batch(self, data: &mut Value, managed: bool) {
        data["permission"] = json!(self);
        if managed {
            data["manager_path"] = self.path("this identity", "the app").into();
            data["next"] = "review_access".into();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::{
        config::{AgentApproval, DisplayAccess},
        permissions::{AppRules, Permissions},
    };

    #[test]
    fn explain_only_the_missing_part_of_a_composite_action() {
        let pkg = "org.example.chat";
        let mut permissions = Permissions::closed();
        permissions.apps.insert(
            pkg.into(),
            AppRules {
                tap: Rule::Deny,
                submit: Rule::Deny,
                ..AppRules::uniform(Rule::Session)
            },
        );
        let p = IdentityPolicy {
            display_access: Some(DisplayAccess::Control),
            approval: AgentApproval::Phone,
            packages: Some(vec![pkg.into()]),
            permissions: Some(permissions),
            acknowledge: Some(false),
            ..Default::default()
        };
        p.validate().unwrap();
        let missing = |target| Setting::denied(&p, RuntimeMode::Root, target);
        assert_eq!(missing(Target::App(pkg, Action::Tap, true)), Setting::Tap);
        assert_eq!(
            missing(Target::App(pkg, Action::Text, true)),
            Setting::Submit
        );
        assert_eq!(missing(Target::Drag(pkg)), Setting::Tap);
        assert_eq!(Setting::hidden("unrelated_tool", &p), None);
        assert!(!manager_path("bad > label").contains("bad"));
        assert!(
            Setting::Tap
                .path("office", pkg)
                .contains("App policies > Choose apps")
        );
        assert!(Setting::Apps.path("office", pkg).ends_with("App policies"));
        assert!(!enabled_actions(&p, RuntimeMode::Root).contains(&"tap"));
    }
}
