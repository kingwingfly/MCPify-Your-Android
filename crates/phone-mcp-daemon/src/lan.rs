//! A LAN listener belongs to one owner-selected local address. It never
//! follows the phone onto a different network without a new owner decision.
use crate::state::DaemonState;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    lan::{self, Interface},
    pqc::write_secret_file,
};
use std::{
    net::{SocketAddrV4, UdpSocket},
    sync::Arc,
};
use tokio::net::TcpListener;

pub struct Listener {
    pub tcp: TcpListener,
    pub addr: SocketAddrV4,
    interface: Interface,
    announcements: Option<UdpSocket>,
}

/// A USB-forwarded, authenticated peer can learn the address that the
/// owner is advertising. A LAN peer can only confirm its own endpoint.
pub fn hint(state: &DaemonState, local: std::net::SocketAddr) -> Option<SocketAddrV4> {
    if state.mode != phone_mcp_core::types::RuntimeMode::Root {
        return None;
    }
    let active = state.lan.borrow();
    let listener = active.as_ref()?;
    (listener.discoverable()
        && (local.ip().is_loopback() || local == listener.addr.into())
        && listener.current())
    .then_some(listener.addr)
}

fn selected(addr: SocketAddrV4, base: SocketAddrV4, interfaces: &[Interface]) -> Result<Interface> {
    ensure!(
        base.ip().is_loopback()
            && addr.port() == base.port()
            && addr.port() >= 1024
            && addr.ip().is_private(),
        "LAN_ADDRESS_CHANGED"
    );
    let mut found = interfaces.iter().filter(|i| i.address == *addr.ip());
    let interface = *found.next().context("LAN_ADDRESS_CHANGED")?;
    ensure!(found.next().is_none(), "LAN_ADDRESS_CHANGED");
    Ok(interface)
}

pub fn choices(state: &DaemonState) -> Vec<String> {
    let Ok(base) = state.config.listen_addr.parse::<SocketAddrV4>() else {
        return vec![];
    };
    let list = lan::interfaces().unwrap_or_default();
    list.iter()
        .map(|i| SocketAddrV4::new(i.address, base.port()))
        .filter(|addr| selected(*addr, base, &list).is_ok())
        .take(16)
        .map(|a| a.to_string())
        .collect()
}

impl Listener {
    pub fn discoverable(&self) -> bool {
        self.announcements.is_some()
    }

    pub fn current(&self) -> bool {
        lan::interfaces().is_ok_and(|list| list.contains(&self.interface))
    }

    pub fn tick(&self) -> bool {
        if !self.current() {
            return false;
        }
        if let Some(socket) = &self.announcements {
            // One-way, no device or certificate identifiers. A failed
            // multicast send must not terminate authenticated TCP clients.
            let _ = socket.send_to(lan::ANNOUNCEMENT, lan::GROUP);
        }
        true
    }
}

pub async fn enable(state: &DaemonState, addr: SocketAddrV4, discover: bool) -> Result<()> {
    let interface = selected(addr, state.config.listen_addr.parse()?, &lan::interfaces()?)?;
    if let Some(active) = state.lan.borrow().as_ref() {
        ensure!(
            active.addr == addr
                && active.interface == interface
                && (!discover || active.discoverable()),
            "LAN_ALREADY_ACTIVE"
        );
        return Ok(());
    }
    let tcp = TcpListener::bind(addr).await.context("LAN_BIND_FAILED")?;
    let announcements = discover
        .then(|| lan::sender(addr))
        .transpose()
        .context("LAN_DISCOVERY_FAILED")?;
    let listener = Arc::new(Listener {
        tcp,
        addr,
        interface,
        announcements,
    });
    ensure!(listener.current(), "LAN_ADDRESS_CHANGED");
    write_secret_file(
        &state.paths.data_dir.join("last-lan.txt"),
        addr.to_string().as_bytes(),
    )?;
    state.lan.send_replace(Some(listener));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // Run only in the isolated network namespace created by test-lan.py.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore]
    async fn isolated_lan_listener_and_announcement() {
        use phone_mcp_core::{
            config::{DaemonConfig, ModePaths},
            types::RuntimeMode,
        };
        use std::{process::Command, time::Duration};
        let parent = std::env::var("PRISM_TEST_PARENT_NET").unwrap();
        use std::os::unix::fs::MetadataExt;
        assert_ne!(
            std::fs::metadata("/proc/self/ns/net")
                .unwrap()
                .ino()
                .to_string(),
            parent
        );
        let links = lan::interfaces().unwrap();
        assert_eq!(links.len(), 5);
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        let cfg = DaemonConfig {
            listen_addr: "127.0.0.1:18764".into(),
            ..Default::default()
        };
        let mut state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            cfg,
            zeroize::Zeroizing::new([42; 32]),
            vec![],
        )
        .unwrap();
        state.mode = RuntimeMode::Root;
        let addr = "10.96.40.5:18764".parse::<SocketAddrV4>().unwrap();
        assert!(state.lan.borrow().is_none());
        assert!(choices(&state).contains(&addr.to_string()));
        let rx = tokio::net::UdpSocket::from_std(lan::receiver(&links).unwrap()).unwrap();
        let mut buf = [0; 128];
        let usb = "127.0.0.1:18764".parse().unwrap();
        assert_eq!(hint(&state, usb), None);
        enable(&state, addr, false).await.unwrap();
        assert_eq!(hint(&state, usb), None);
        assert!(state.lan.borrow().as_ref().unwrap().tick());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv_from(&mut buf))
                .await
                .is_err()
        );
        state.lan.send_replace(None);
        enable(&state, addr, true).await.unwrap();
        assert_eq!(hint(&state, usb), Some(addr));
        assert_eq!(hint(&state, addr.into()), Some(addr));
        assert_eq!(hint(&state, "10.96.40.4:18764".parse().unwrap()), None);
        let listener = state.lan.borrow().clone().unwrap();
        assert_eq!(listener.tcp.local_addr().unwrap(), addr.into());
        assert!(listener.tick());
        let (n, source) = tokio::time::timeout(Duration::from_secs(2), rx.recv_from(&mut buf))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(source, addr.into());
        assert_eq!(&buf[..n], lan::ANNOUNCEMENT);
        assert!(
            Command::new("ip")
                .args(["addr", "del", "10.96.40.5/24", "dev", "prism0"])
                .status()
                .unwrap()
                .success()
        );
        assert!(!listener.tick());
        assert_eq!(hint(&state, usb), None);
        state.lan.send_replace(None);
        drop(listener);
        assert!(!choices(&state).contains(&addr.to_string()));
        assert!(enable(&state, addr, true).await.is_err());
        state.store.shutdown();
    }

    #[test]
    fn reject_stale_wildcard_or_unapproved_listener() {
        let base = "127.0.0.1:8765".parse().unwrap();
        for addr in [
            "0.0.0.0:8765",
            "127.0.0.1:8765",
            "192.168.1.5:8765",
            "192.168.1.5:1",
        ] {
            assert!(selected(addr.parse().unwrap(), base, &[]).is_err());
        }
    }
}
