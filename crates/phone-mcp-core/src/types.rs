use std::fmt;
use std::str::FromStr;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

fn default_true() -> bool {
    true
}

/// A subscription name is scoped to the paired Agent. Preserve case exactly.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionName(String);

impl SubscriptionName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for SubscriptionName {
    type Err = &'static str;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        if (1..=32).contains(&name.len())
            && name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            Ok(Self(name.into()))
        } else {
            Err("use 1–32 ASCII letters, digits, _ or -, starting with a letter or digit")
        }
    }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PeerRole {
    Bridge,
    Capture,
    #[serde(rename = "vdhost", alias = "vd_host")]
    VdHost,
}

impl fmt::Display for PeerRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bridge => f.write_str("bridge"),
            Self::Capture => f.write_str("capture"),
            Self::VdHost => f.write_str("vdhost"),
        }
    }
}

impl FromStr for PeerRole {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "bridge" | "prism" => Ok(Self::Bridge),
            "capture" => Ok(Self::Capture),
            "vdhost" | "vd_host" | "vd-host" => Ok(Self::VdHost),
            other => anyhow::bail!(
                "invalid peer role '{other}' (expected 'bridge', 'capture' or 'vdhost')"
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VdTouchAction {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum VdInputEvent {
    Touch {
        action: VdTouchAction,
        x: f32,
        y: f32,
    },
    Key {
        keycode: i32,
    },
    TextPaste {
        text: String,
    },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct KillSwitch {
    pub capture_paused: bool,
    pub act_paused: bool,
    #[serde(default)]
    pub allow_lockscreen_vd: bool,
    #[serde(default = "default_true")]
    pub vd_bubble_enabled: bool,
}

impl Default for KillSwitch {
    fn default() -> Self {
        Self {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        }
    }
}

/// Identifies one completed handoff. The app, geometry, and owner stay on the phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VdHandoff {
    pub display_id: u32,
    pub closed_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct VirtualDisplayInfo {
    pub active: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_id: Option<String>,
    #[serde(default)]
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_id: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dpi: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_pkg: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_sha256: Option<String>,
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub allow_lockscreen_vd: bool,
    #[serde(default)]
    pub human_locked: bool,
    #[serde(default)]
    pub human_yield_remaining_ms: u64,
    #[serde(default)]
    pub app_exited: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HealthStatus {
    pub daemon_ver: String,
    pub mode: RuntimeMode,
    pub uid: u32,
    pub started_at_ms: i64,
    pub updated_at_ms: i64,
    pub bridge_connected: bool,
    #[serde(default)]
    pub capture_connected: bool,
    #[serde(default)]
    pub listener_connected: bool,
    #[serde(default)]
    pub vdhost_connected: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_flavor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bridge_uid: Option<u32>,
    pub capture_paused: bool,
    pub act_paused: bool,
    #[serde(default)]
    pub allow_lockscreen_vd: bool,
    #[serde(default = "default_true")]
    pub vd_bubble_enabled: bool,
    pub event_count: u64,
    pub rule_count: usize,
    pub listen_addr: String,
    pub pqc_kex: String,
    pub pqc_sig: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub virtual_display: Option<VirtualDisplayInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub virtual_displays: Vec<VirtualDisplayInfo>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout_id: Option<String>,
    pub captured_at_ms: i64,
    pub foreground_pkg: String,
    pub display: [u32; 2],
    #[serde(default)]
    pub display_id: u32,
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

#[derive(Clone)]
pub struct TlsSessionAuth {
    pub agent_id: Option<String>,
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
    #[serde(default)]
    pub display_id: u32,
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

// ---------------------------------------------------------------------------
// Phase 3A/3B Shared DTOs (Managed VirtualDisplay Pool)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum VirtualDisplayOp {
    Create,
    Status,
    List,
    Destroy,
    DestroyAll,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct McpManageVirtualDisplayResponse {
    pub virtual_display: VirtualDisplayInfo,
    #[serde(default)]
    pub virtual_displays: Vec<VirtualDisplayInfo>,
    pub changed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subscription_names_are_literal_case_sensitive_identifiers() {
        for name in ["0", "Daily_Reports-2", &"x".repeat(32)] {
            assert_eq!(name.parse::<SubscriptionName>().unwrap().as_str(), name);
        }
        for name in [
            "",
            "_x",
            "-x",
            "a b",
            "a\nb",
            "x\"y",
            "x/y",
            "中文",
            &"x".repeat(33),
        ] {
            assert!(name.parse::<SubscriptionName>().is_err());
        }
    }

    #[test]
    fn phase3_virtual_display_dtos_and_backward_compat_defaults() {
        // KillSwitch::default() keeps allow_lockscreen_vd=false and vd_bubble_enabled=true
        let ks_default = KillSwitch::default();
        assert!(!ks_default.capture_paused);
        assert!(!ks_default.act_paused);
        assert!(!ks_default.allow_lockscreen_vd);
        assert!(ks_default.vd_bubble_enabled);

        // Legacy ScreenTreeDto & McpActExecResponse without display_id default to 0
        let tree: ScreenTreeDto = serde_json::from_str(
            r#"{"snapshot_id":"s1","captured_at_ms":1,"foreground_pkg":"pkg","display":[1080,2340],"source":"shell_helper","elements":[]}"#,
        )
        .unwrap();
        assert_eq!(tree.display_id, 0);

        let act: McpActExecResponse =
            serde_json::from_str(r#"{"executed":true,"action":"tap","foreground_pkg":"pkg"}"#)
                .unwrap();
        assert_eq!(act.display_id, 0);

        // Legacy KillSwitch & HealthStatus without Phase 3A/3B fields default safely
        let ks: KillSwitch =
            serde_json::from_str(r#"{"capture_paused":false,"act_paused":false}"#).unwrap();
        assert!(!ks.allow_lockscreen_vd);
        assert!(ks.vd_bubble_enabled);

        let health: HealthStatus = serde_json::from_str(
            r#"{"daemon_ver":"0.1.0","mode":"root","uid":0,"started_at_ms":1,"updated_at_ms":2,"bridge_connected":true,"capture_paused":false,"act_paused":false,"event_count":0,"rule_count":0,"listen_addr":"127.0.0.1:8765","pqc_kex":"SECP384R1MLKEM1024","pqc_sig":"ML-DSA-87"}"#,
        )
        .unwrap();
        assert!(!health.allow_lockscreen_vd);
        assert!(health.vd_bubble_enabled);
        assert!(!health.vdhost_connected);
        assert!(health.virtual_display.is_none());
        assert!(health.virtual_displays.is_empty());

        // Legacy VirtualDisplayInfo without Phase 3B/3C fields defaults cleanly
        let legacy_vd: VirtualDisplayInfo =
            serde_json::from_str(r#"{"active":true,"display_id":4,"idle_timeout_secs":600}"#)
                .unwrap();
        assert_eq!(legacy_vd.name, "");
        assert!(!legacy_vd.allow_lockscreen_vd);
        assert!(!legacy_vd.human_locked);
        assert_eq!(legacy_vd.human_yield_remaining_ms, 0);
        assert!(legacy_vd.app_label.is_none());
        assert!(legacy_vd.icon_sha256.is_none());

        // PeerRole & VdInputEvent roundtrip
        assert_eq!("bridge".parse::<PeerRole>().unwrap(), PeerRole::Bridge);
        assert_eq!("vdhost".parse::<PeerRole>().unwrap(), PeerRole::VdHost);
        assert_eq!("vd_host".parse::<PeerRole>().unwrap(), PeerRole::VdHost);
        assert_eq!(
            serde_json::to_string(&PeerRole::VdHost).unwrap(),
            "\"vdhost\""
        );

        let touch_ev = VdInputEvent::Touch {
            action: VdTouchAction::Down,
            x: 320.5,
            y: 640.0,
        };
        let touch_json = serde_json::to_value(&touch_ev).unwrap();
        assert_eq!(touch_json["kind"], "touch");
        assert_eq!(touch_json["action"], "down");
        assert_eq!(
            serde_json::from_value::<VdInputEvent>(touch_json).unwrap(),
            touch_ev
        );

        let key_ev = VdInputEvent::Key { keycode: 4 };
        assert_eq!(serde_json::to_value(&key_ev).unwrap()["kind"], "key");
        let paste_ev = VdInputEvent::TextPaste {
            text: "你好".into(),
        };
        assert_eq!(
            serde_json::to_value(&paste_ev).unwrap()["kind"],
            "text_paste"
        );

        // VirtualDisplayOp (including List & DestroyAll) & McpManageVirtualDisplayResponse round-trip
        assert_eq!(
            serde_json::from_str::<VirtualDisplayOp>("\"create\"").unwrap(),
            VirtualDisplayOp::Create
        );
        assert_eq!(
            serde_json::from_str::<VirtualDisplayOp>("\"list\"").unwrap(),
            VirtualDisplayOp::List
        );
        assert_eq!(
            serde_json::from_str::<VirtualDisplayOp>("\"destroy_all\"").unwrap(),
            VirtualDisplayOp::DestroyAll
        );
        assert_eq!(
            serde_json::to_string(&VirtualDisplayOp::DestroyAll).unwrap(),
            "\"destroy_all\""
        );

        let vd1 = VirtualDisplayInfo {
            layout_id: None,
            active: true,
            name: "default".into(),
            display_id: Some(4),
            width: Some(1080),
            height: Some(2340),
            dpi: Some(440),
            foreground_pkg: Some("com.android.settings".into()),
            app_label: Some("设置".into()),
            icon_sha256: Some("aabbcc".into()),
            idle_timeout_secs: 600,
            allow_lockscreen_vd: false,
            human_locked: false,
            human_yield_remaining_ms: 0,
            app_exited: false,
        };
        let vd2 = VirtualDisplayInfo {
            layout_id: None,
            active: true,
            name: "reader".into(),
            display_id: Some(5),
            width: Some(1080),
            height: Some(2340),
            dpi: Some(440),
            foreground_pkg: None,
            app_label: None,
            icon_sha256: None,
            idle_timeout_secs: 600,
            allow_lockscreen_vd: false,
            human_locked: true,
            human_yield_remaining_ms: 4200,
            app_exited: true,
        };
        let resp = McpManageVirtualDisplayResponse {
            virtual_display: vd1.clone(),
            virtual_displays: vec![vd1, vd2],
            changed: true,
        };
        let enc = serde_json::to_string(&resp).unwrap();
        let dec: McpManageVirtualDisplayResponse = serde_json::from_str(&enc).unwrap();
        assert_eq!(dec, resp);
        assert_eq!(dec.virtual_displays.len(), 2);
        assert!(!dec.virtual_displays[0].app_exited);
        assert!(dec.virtual_displays[1].app_exited);
        // Backward-compat default when `app_exited` is omitted from JSON
        let legacy_vd: VirtualDisplayInfo =
            serde_json::from_str(r#"{"active":true,"idle_timeout_secs":600}"#).unwrap();
        assert!(!legacy_vd.app_exited);
    }
}
