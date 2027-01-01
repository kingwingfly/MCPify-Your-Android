//! Bounded diagnostics for one connection. Keep endpoints on the private
//! viewer input pipe. Only a path category can cross the panel socket.
use super::AdbLink;
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkPath {
    Adb(AdbLink),
    Lan,
    Tunnel,
}

/// Gateway to its own viewer only. Snapshot both values on the same dial.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GatewayTarget {
    pub addr: SocketAddr,
    pub path: LinkPath,
}

impl GatewayTarget {
    pub fn direct(addr: SocketAddr) -> Self {
        let path = if addr.ip().is_loopback() {
            LinkPath::Tunnel
        } else {
            LinkPath::Lan
        };
        Self { addr, path }
    }

    pub fn valid(&self) -> bool {
        self.addr.port() != 0
            && match self.path {
                LinkPath::Adb(_) | LinkPath::Tunnel => self.addr.ip().is_loopback(),
                LinkPath::Lan => {
                    matches!(self.addr.ip(), std::net::IpAddr::V4(ip) if ip.is_private())
                }
            }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkPhase {
    #[default]
    Idle,
    Connecting,
    Online,
    Offline,
    Reconnecting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LinkIssue {
    Adb,
    Unreachable,
    Handshake,
    Timeout,
    Closed,
    Interrupted,
    Access,
}

/// One owner-requested check. A successful check is not a routing decision.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LanCheck {
    #[default]
    Unchecked,
    Checking,
    Verified,
    Alias,
    OffLink,
    NoAdvertisement,
    Unreachable,
    Unverified,
    Busy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LinkStatus {
    pub phase: LinkPhase,
    pub path: Option<LinkPath>,
    /// TCP connect through TLS authentication. Excludes transport selection,
    /// failed candidates, waiting for a phone decision and tool execution.
    pub setup_ms: Option<u32>,
    pub last_issue: Option<LinkIssue>,
}

impl LinkStatus {
    pub fn connecting(&mut self) {
        if self.phase == LinkPhase::Online {
            self.offline(LinkIssue::Closed);
        }
        self.phase = if self.last_issue.is_some() {
            LinkPhase::Reconnecting
        } else {
            LinkPhase::Connecting
        };
    }

    pub fn online(&mut self, path: LinkPath, elapsed: Duration) {
        self.phase = LinkPhase::Online;
        self.path = Some(path);
        self.setup_ms = Some(elapsed.as_millis().clamp(1, u32::MAX as u128) as u32);
    }

    pub fn offline(&mut self, issue: LinkIssue) {
        self.phase = LinkPhase::Offline;
        self.last_issue = Some(issue);
        self.path = None;
        self.setup_ms = None;
    }
}

/// Return path from a single child. Control is its UI mode, never a grant.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ViewerReport {
    pub link: LinkStatus,
    pub control: bool,
    /// GPUI has presented a decoded frame for this stream. No pixels,
    /// display identifiers or application data cross the reporting pipe.
    #[serde(default)]
    pub video: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_path_does_not_relabel_a_live_session() {
        let mut first = LinkStatus::default();
        first.connecting();
        assert_eq!(first.phase, LinkPhase::Connecting);
        first.online(LinkPath::Adb(AdbLink::Usb), Duration::from_millis(7));
        let mut next = first;
        next.offline(LinkIssue::Interrupted);
        next.connecting();
        assert_eq!(next.phase, LinkPhase::Reconnecting);
        assert_eq!((next.path, next.setup_ms), (None, None));
        next.online(LinkPath::Lan, Duration::from_millis(15));
        assert_eq!(first.path, Some(LinkPath::Adb(AdbLink::Usb)));
        assert_eq!(next.last_issue, Some(LinkIssue::Interrupted));
        assert_eq!(next.setup_ms, Some(15));
    }

    #[test]
    fn target_and_report_are_not_interchangeable() {
        let mut target = GatewayTarget::direct("10.0.0.1:8765".parse().unwrap());
        assert!(target.valid());
        assert!(
            serde_json::from_value::<ViewerReport>(serde_json::to_value(target).unwrap()).is_err()
        );
        target.path = LinkPath::Adb(AdbLink::Usb);
        assert!(!target.valid());
        assert!(!GatewayTarget::direct("192.0.2.11:8765".parse().unwrap()).valid());
    }
}
