//! An address is a hint, never an identity. This is used only before a new
//! pinned TLS connection, never in the request/response or replay paths.
use crate::{ActiveUpstream, PqcMtlsClient};
use anyhow::{Context, Result, bail};
use http::{Request, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use parking_lot::Mutex;
use phone_mcp_core::lan::{self, Interface};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};
use tokio::sync::watch;
use tokio::{net::UdpSocket, time::timeout};

pub(crate) struct Discovery {
    port: u16,
    automatic: bool,
    fallback: Option<SocketAddr>,
    // Shared only inside one owner route. No credentials, grants or sessions.
    active: watch::Sender<Option<SocketAddr>>,
    // Learned over a verified ADB forward. Never publish it as active until
    // an independent LAN connection authenticates and confirms discovery.
    forwarded_hint: Mutex<Option<SocketAddr>>,
    search: tokio::sync::Mutex<()>,
}

fn candidate(links: &[Interface], port: u16, source: SocketAddr, payload: &[u8]) -> bool {
    payload == lan::ANNOUNCEMENT && on_link(links, port, source)
}

fn on_link(links: &[Interface], port: u16, source: SocketAddr) -> bool {
    source.port() == port
        && matches!(source, SocketAddr::V4(addr) if links.iter().any(|l| l.has_peer(*addr.ip())))
}

/// Private control exchange on this exact TLS stream. No hint in MCP, panel
/// snapshots, command lines or configuration. Older phones return 404.
async fn advertised(client: &PqcMtlsClient, server: &mut ActiveUpstream) -> Option<SocketAddr> {
    let path = "/internal/agent/lan";
    let host = &client.config.server_name;
    let req = Request::head(if server.alpn == "h2" {
        format!("https://{host}{path}")
    } else {
        path.to_owned()
    })
    .header(http::header::HOST, host)
    .body(Full::new(Bytes::new()))
    .ok()?;
    let res = timeout(Duration::from_secs(1), server.send_request(req))
        .await
        .ok()?
        .ok()?;
    if res.status() != StatusCode::NO_CONTENT {
        return None;
    }
    let mut values = res.headers().get_all("x-prism-lan").iter();
    let address = values.next()?.to_str().ok()?.parse().ok()?;
    values.next().is_none().then_some(address)
}

impl Discovery {
    pub fn new(port: u16, automatic: bool, fallback: Option<Ipv4Addr>) -> Self {
        Self {
            port,
            automatic,
            fallback: fallback.map(|ip| SocketAddr::from((ip, port))),
            active: watch::channel(None).0,
            forwarded_hint: Mutex::new(None),
            search: tokio::sync::Mutex::new(()),
        }
    }

    pub fn automatic(&self) -> bool {
        self.automatic
    }

    pub fn has_fallback(&self) -> bool {
        self.fallback.is_some()
    }

    pub fn active(&self) -> Option<SocketAddr> {
        *self.active.borrow()
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<SocketAddr>> {
        self.active.subscribe()
    }

    async fn try_address(
        &self,
        client: &PqcMtlsClient,
        addr: SocketAddr,
        from_forward: bool,
    ) -> Result<ActiveUpstream> {
        let budget = if addr.ip().is_loopback() {
            6_000
        } else {
            1_500
        };
        let mut upstream = timeout(
            Duration::from_millis(budget),
            client.handshake(&addr.to_string()),
        )
        .await
        .context("endpoint verification timed out")??;
        if self.automatic && addr.ip().is_loopback() && client.forward.is_some() {
            let hint = advertised(client, &mut upstream).await.filter(|candidate| {
                lan::interfaces().is_ok_and(|links| on_link(&links, self.port, *candidate))
            });
            *self.forwarded_hint.lock() = hint;
        } else if from_forward && advertised(client, &mut upstream).await != Some(addr) {
            bail!("LAN discovery is no longer enabled at the advertised endpoint");
        }
        self.active
            .send_if_modified(|old| old.replace(addr) != Some(addr));
        Ok(upstream)
    }

    pub(crate) async fn dial(&self, client: &PqcMtlsClient) -> Result<ActiveUpstream> {
        // USB/explicit transport first. A live session is never moved merely
        // because a different transport became available.
        let preferred = if let Some(forward) = &client.forward {
            forward.ensure().await.ok()
        } else {
            client.config.target_addr.parse().ok()
        };
        if let Some(addr) = preferred
            && let Ok(upstream) = self.try_address(client, addr, false).await
        {
            return Ok(upstream);
        }
        timeout(Duration::from_secs(6), self.discover(client, preferred))
            .await
            .context("paired phone unavailable on the local network")?
    }

    async fn discover(
        &self,
        client: &PqcMtlsClient,
        preferred: Option<SocketAddr>,
    ) -> Result<ActiveUpstream> {
        let _guard = self.search.lock().await;
        let links = lan::interfaces()?;
        let hint = *self.forwarded_hint.lock();
        let cached = self.active();
        let mut tried = Vec::<Ipv4Addr>::new();
        for addr in [cached, self.fallback, hint].into_iter().flatten() {
            let SocketAddr::V4(v4) = addr else { continue };
            if Some(addr) == preferred
                || !on_link(&links, self.port, addr)
                || tried.contains(v4.ip())
            {
                continue;
            }
            tried.push(*v4.ip());
            // A fixed address is explicit permission to dial just this host.
            // Learned USB hints require continued advertising on the phone.
            let from_forward = Some(addr) == hint && Some(addr) != self.fallback;
            if let Ok(upstream) = self.try_address(client, addr, from_forward).await {
                return Ok(upstream);
            }
        }
        if !self.automatic {
            bail!("paired phone unavailable at the configured LAN fallback");
        }
        let socket = UdpSocket::from_std(lan::receiver(&links)?)?;
        let mut buf = [0_u8; 64];
        // Bound both packet processing and failed handshakes. Never take a
        // destination, path, service name or port from a datagram payload.
        for _ in 0..64 {
            let (len, source) = socket.recv_from(&mut buf).await?;
            if !candidate(&links, self.port, source, &buf[..len]) {
                continue;
            }
            let SocketAddr::V4(addr) = source else {
                continue;
            };
            if tried.contains(addr.ip()) {
                continue;
            }
            tried.push(*addr.ip());
            if let Ok(upstream) = self.try_address(client, source, false).await {
                return Ok(upstream);
            }
            if tried.len() >= 4 {
                break;
            }
        }
        bail!("no authenticated phone found on the local network")
    }
}

#[cfg(test)]
#[path = "lan_tests.rs"]
mod tests;
