use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeMode {
    Root,
    Shell,
}

impl fmt::Display for RuntimeMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Root => f.write_str("root"),
            Self::Shell => f.write_str("shell"),
        }
    }
}

impl FromStr for RuntimeMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "root" => Ok(Self::Root),
            "shell" | "noroot" => Ok(Self::Shell),
            other => anyhow::bail!("invalid runtime mode '{other}' (expected 'root' or 'shell')"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    Readonly,
    Act,
}

impl fmt::Display for ClientRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Readonly => f.write_str("readonly"),
            Self::Act => f.write_str("act"),
        }
    }
}

impl FromStr for ClientRole {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "readonly" | "ro" => Ok(Self::Readonly),
            "act" => Ok(Self::Act),
            other => anyhow::bail!("invalid client role '{other}' (expected 'readonly' or 'act')"),
        }
    }
}

impl ClientRole {
    pub fn allows_readonly(self) -> bool {
        matches!(self, Self::Readonly | Self::Act)
    }

    pub fn allows_act(self) -> bool {
        matches!(self, Self::Act)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum RuleAction {
    Ignore,
    CaptureOnly,
    CaptureAndDismiss,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CaptureRule {
    pub id: String,
    pub package: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title_regex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_regex: Option<String>,
    pub action: RuleAction,
    #[serde(default = "default_true")]
    pub pseudonymize: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KillSwitch {
    pub capture_paused: bool,
    pub act_paused: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HealthStatus {
    pub daemon_ver: String,
    pub mode: RuntimeMode,
    pub uid: u32,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub bridge_connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_flavor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_uid: Option<u32>,
    pub capture_paused: bool,
    pub act_paused: bool,
    pub event_count: u64,
    pub rule_count: usize,
    pub listen_addr: String,
    pub pqc_kex: String,
    pub pqc_sig: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum EventSource {
    Notification,
    ShareIntent,
    ManualNote,
}

impl EventSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Notification => "notification",
            Self::ShareIntent => "share_intent",
            Self::ManualNote => "manual_note",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct StoredEvent {
    pub id: i64,
    pub package: String,
    pub app_label: String,
    pub conv_key: String,
    pub title: String,
    pub sender: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub is_group: bool,
    pub posted_at_ms: i64,
    pub captured_at_ms: i64,
    pub silently_dismissed: bool,
    pub consumed: bool,
    pub source: EventSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ConversationSummary {
    pub conv_key: String,
    pub package: String,
    pub app_label: String,
    pub title: String,
    pub last_sender: String,
    pub last_preview: String,
    pub unread_count: u64,
    pub last_event_id: i64,
    pub last_ts_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UiElement {
    pub eid: u32,
    pub class_short: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub res_id: Option<String>,
    pub bounds: [i32; 4],
    pub center: [i32; 2],
    pub clickable: bool,
    pub scrollable: bool,
    pub editable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<bool>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScreenTreeDto {
    pub snapshot_id: String,
    pub captured_at_ms: i64,
    pub foreground_pkg: String,
    pub display: [u32; 2],
    pub source: String,
    pub elements: Vec<UiElement>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClipboardDto {
    pub available: bool,
    pub locked: bool,
    pub sensitive_redacted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_pkg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpQueryNotificationsResponse {
    pub items: Vec<StoredEvent>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_after_id: Option<i64>,
    pub has_more: bool,
    pub latest_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpListConversationsResponse {
    pub conversations: Vec<ConversationSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpListRulesResponse {
    pub rules: Vec<CaptureRule>,
}

#[derive(Clone, Debug)]
pub struct TlsSessionAuth {
    pub cert_sha384: [u8; 48],
    pub cert_sha384_hex: String,
    pub client_cert_der: Vec<u8>,
    pub role: ClientRole,
    pub client_label: String,
    pub exporter_key: Zeroizing<[u8; 32]>,
}

// ---------------------------------------------------------------------------
// Phase 2 Shared DTOs (/mcp/act)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsumeInboxAction {
    MarkRead,
    Archive,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpConsumeInboxResponse {
    pub affected_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watermark_id: Option<i64>,
    pub action: ConsumeInboxAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ScrollDirection {
    Down,
    Up,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ScrollFeedItem {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desc: Option<String>,
    pub bounds: [i32; 4],
    pub page_idx: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpReadScrollFeedResponse {
    pub pages_read: u32,
    pub stopped_reason: String,
    pub foreground_pkg: String,
    pub items: Vec<ScrollFeedItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AndroidKey {
    Back,
    Home,
    Recents,
    Enter,
    Delete,
    VolumeUp,
    VolumeDown,
    Wake,
}

impl AndroidKey {
    pub fn keycode(self) -> u32 {
        match self {
            Self::Back => 4,
            Self::Home => 3,
            Self::Recents => 187,
            Self::Enter => 66,
            Self::Delete => 67,
            Self::VolumeUp => 24,
            Self::VolumeDown => 25,
            Self::Wake => 224,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpActExecResponse {
    pub executed: bool,
    pub action: String,
    pub foreground_pkg: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_xy: Option<[i32; 2]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ManageRuleOp {
    List,
    Upsert,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpManageRulesResponse {
    pub rules: Vec<CaptureRule>,
    pub changed: bool,
}
