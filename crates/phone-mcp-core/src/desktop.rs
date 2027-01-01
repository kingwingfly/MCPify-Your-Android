//! Local Linux desktop control messages. The live socket verifies SO_PEERCRED
//! and never accepts paths. Offline edits use a separate owner-only child.
use serde::{Deserialize, Serialize};
use std::{
    io, net::Ipv4Addr, os::linux::net::SocketAddrExt, os::unix::net::SocketAddr, path::Path,
};

pub mod link;

pub const MAX_REPLY: usize = 1024 * 1024;
pub const MAX_COMMAND: u64 = 1024;

/// A local transport hint, never a phone identity or proof of authorization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AdbLink {
    Usb,
    Wireless,
    Emulator,
    Unknown,
}

impl AdbLink {
    pub fn classify(target: &str, usb: bool) -> Self {
        if usb {
            Self::Usb
        } else if target
            .parse::<std::net::SocketAddr>()
            .is_ok_and(|addr| addr.port() != 0)
            || (target.starts_with("adb-")
                && target
                    .trim_end_matches('.')
                    .ends_with("._adb-tls-connect._tcp"))
        {
            Self::Wireless
        } else if target
            .strip_prefix("emulator-")
            .is_some_and(|n| n.parse::<u16>().is_ok())
        {
            Self::Emulator
        } else {
            Self::Unknown
        }
    }
}

/// Owner input for the alternate LAN path. A name is a key in /etc/hosts,
/// never a DNS name to pass to a socket or the TLS server name verifier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum LanFallback {
    Address(Ipv4Addr),
    Alias(String),
}

impl LanFallback {
    pub fn valid(&self) -> bool {
        match self {
            Self::Address(ip) => ip.is_private(),
            Self::Alias(name) => {
                let name = name.strip_suffix('.').unwrap_or(name);
                name.len() <= 253
                    && name.bytes().any(|b| b.is_ascii_alphabetic())
                    && !name
                        .rsplit('.')
                        .next()
                        .is_some_and(|last| last.eq_ignore_ascii_case("localhost"))
                    && name.split('.').all(|label| {
                        (1..=63).contains(&label.len())
                            && !label.starts_with('-')
                            && !label.ends_with('-')
                            && label
                                .bytes()
                                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    })
            }
        }
    }
}

impl std::str::FromStr for LanFallback {
    type Err = ();

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let target = value
            .parse()
            .map(Self::Address)
            .unwrap_or_else(|_| Self::Alias(value.to_owned()));
        target.valid().then_some(target).ok_or(())
    }
}

impl std::fmt::Display for LanFallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Address(ip) => ip.fmt(f),
            Self::Alias(name) => f.write_str(name),
        }
    }
}

/// Profile references for the desktop editor, never sent over the live socket.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct RouteDraft {
    pub name: String,
    pub profile: String,
    pub client_uid: u32,
    pub act: bool,
    pub adb: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan_discovery: bool,
    /// Owner-entered only. Never populated from USB, multicast or a live snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_fallback: Option<LanFallback>,
    pub auto_renew: bool,
}

impl RouteDraft {
    /// A prefilled address belongs to the original phone and desktop account.
    pub fn clear_inherited_fallback(&mut self, previous: Option<&Self>) {
        if let Some(old) = previous
            && (old.profile != self.profile || old.client_uid != self.client_uid)
            && old.lan_fallback == self.lan_fallback
        {
            self.lan_fallback = None;
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum SetupRequest {
    List,
    SaveRoute {
        original: Option<String>,
        route: RouteDraft,
    },
    RemoveRoute {
        route: String,
    },
    Export {
        route: String,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum SetupOutcome {
    Ok,
    InvalidConfig,
    InvalidRoute,
    Duplicate,
    UnknownRoute,
    ProfileRejected,
    StorageFailure,
    Unavailable,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SetupReply {
    pub routes: Vec<RouteDraft>,
    pub outcome: SetupOutcome,
    pub export: Option<String>,
}

pub fn address(owner: u32, file: &Path) -> io::Result<SocketAddr> {
    let hash = crate::pqc::sha384_hex(file.canonicalize()?.as_os_str().as_encoded_bytes());
    SocketAddr::from_abstract_name(
        format!("io.local.phonemcp.panel.v1.{owner}.{}", &hash[..32]).as_bytes(),
    )
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Snapshot,
    /// Live client details for one expanded route. No defaults in Snapshot.
    Clients {
        route: String,
        client_uid: u32,
    },
    /// One-shot lookup for the selected route's bindings or the export form.
    /// Returns a SubscriptionList, independently of regular status snapshots.
    Subscriptions {
        route: String,
        client_uid: u32,
    },
    Refresh {
        route: String,
    },
    /// Check only the installed route. The panel cannot supply a destination.
    CheckLan {
        route: String,
        client_uid: u32,
    },
    Disconnect {
        route: String,
    },
    Pause {
        route: String,
    },
    Resume {
        route: String,
    },
    PauseAll,
    OpenViewer {
        route: String,
    },
    CloseViewer {
        route: String,
    },
    SetAutoPreview {
        route: String,
        enabled: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionList {
    pub subscriptions: Vec<SubscriptionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SubscriptionInfo {
    pub binding_id: crate::types::BindingId,
    pub name: String,
    pub paused: bool,
    pub pending: u64,
    pub last_ack_ms: Option<u64>,
    pub gap: bool,
}

impl SubscriptionList {
    pub fn valid(&self) -> bool {
        self.subscriptions.len() <= 8
            && self.subscriptions.iter().enumerate().all(|(i, item)| {
                item.name.parse::<crate::types::SubscriptionName>().is_ok()
                    && !self.subscriptions[..i]
                        .iter()
                        .any(|prev| prev.name == item.name || prev.binding_id == item.binding_id)
            })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Snapshot {
    pub routes: Vec<RouteInfo>,
    pub outcome: Outcome,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Outcome {
    Ok,
    UnknownRoute,
    ReadOnly,
    ViewerUnavailable,
    StorageFailure,
    Unavailable,
}

/// Bounded owner-facing stages. Do not forward ADB or TLS error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProbeIssue {
    Renewing,
    Profile,
    Adb,
    Unreachable,
    Handshake,
    Session,
    Timeout,
    Status,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RouteInfo {
    pub name: String,
    pub client_uid: u32,
    pub act: bool,
    pub adb: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lan_discovery: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_lan_fallback: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lan_check: Option<link::LanCheck>,
    pub auto_renew: bool,
    #[serde(default)]
    pub using_lan: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adb_link: Option<AdbLink>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<ProbeIssue>,
    pub expires_at: Option<i64>,
    pub renewal_pending: bool,
    pub paused: bool,
    pub readers: u8,
    pub controllers: u8,
    pub viewer: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub viewer_report: Option<link::ViewerReport>,
    #[serde(default)]
    pub usb_preferred: bool,
    /// One entry per live local MCP connection, independent of the health probe.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<(crate::types::ClientRole, link::LinkStatus)>,
    #[serde(default)]
    pub auto_preview: bool,
    /// Absent on older Gateways and false when a command line flag overrides the route.
    #[serde(default)]
    pub can_set_auto_preview: bool,
    pub checking: bool,
    pub connection: Connection,
    pub events: Vec<Activity>,
    #[serde(default)]
    pub current: Option<CurrentTask>,
}

/// Only on the owner socket's route-specific Clients request. Client family
/// and preference are untrusted presentation metadata, never authorization.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectedClient {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<link::LinkStatus>,
    pub client: Option<crate::client_config::ClientFormat>,
    pub role: crate::types::ClientRole,
    pub binding: Option<crate::types::BindingId>,
    pub current: Option<CurrentTask>,
    pub waiting: bool,
    /// Display only. Applies to the existing Act transport and its current
    /// MCP session. Absence means unavailable, never an authorization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<SessionGrant>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SessionGrant {
    Inactive,
    UntilDisconnect,
    Seconds(u32),
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AppScope {
    Global,
    Listed(u8),
}

/// Only fixed categories and relative time cross the local panel socket.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct CurrentTask {
    pub action: ToolAction,
    pub seconds: u64,
    pub concurrent: usize,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ToolAction {
    Tap,
    Swipe,
    Type,
    Key,
    Scroll,
    Batch,
    ReadScreen,
    ReadMessages,
    ConfirmProgress,
    WaitFor,
    Display,
    Handoff,
    Launch,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum Connection {
    #[default]
    Pending,
    Offline,
    Online(Phone),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Phone {
    /// Only from the paired phone's authenticated panel probe. Never a route alias.
    #[serde(default)]
    pub identity: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub approval_pending: bool,
    #[serde(default)]
    pub approval: Option<crate::config::AgentApproval>,
    #[serde(default)]
    pub display_access: Option<crate::config::DisplayAccess>,
    #[serde(default)]
    pub acknowledge: Option<bool>,
    /// Never treat a phone that omits this capability as a confirmed denial.
    #[serde(default)]
    pub shared_conversations: Option<bool>,
    /// Counts of configured grants, not a query for retained messages.
    #[serde(default)]
    pub chat_grants: Option<u8>,
    #[serde(default)]
    pub app_scope: Option<AppScope>,
    /// A union of capability tags, never app names or client-supplied labels.
    #[serde(default)]
    pub actions: Option<Vec<crate::permissions::Action>>,
    #[serde(default)]
    pub viewer_access: Option<crate::config::DisplayAccess>,
    #[serde(default)]
    pub viewer_destroy: Option<bool>,
    pub battery_pct: Option<u8>,
    pub charging: Option<bool>,
    pub act_paused: bool,
    pub displays: Vec<Display>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Display {
    pub id: u32,
    pub name: String,
    pub app: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub human_locked: bool,
    #[serde(default)]
    pub human_active: bool,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct Activity {
    pub at: u64,
    pub event: Event,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum Event {
    ReaderOpened,
    ReaderClosed,
    ActOpened,
    ActClosed,
    Disconnected,
    Paused,
    Resumed,
    ViewerOpened,
    ViewerClosed,
    Online,
    Offline,
    ProgressRequested,
    InputRequested,
    DisplayRequested,
    LaunchRequested,
    ReadRequested,
}
