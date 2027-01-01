//! An address is a hint, never an identity. This is used only before a new
//! pinned TLS connection, never in the request/response or replay paths.
use crate::{ActiveUpstream, PqcMtlsClient};
use anyhow::{Context, Result, bail};
use http::{Request, StatusCode};
use http_body_util::Full;
use hyper::body::Bytes;
use parking_lot::Mutex;
use phone_mcp_core::{
    desktop::{
        LanFallback,
        link::{LanCheck, LinkPath},
    },
    lan::{self, Interface},
};
use std::{
    net::{Ipv4Addr, SocketAddr},
    time::Duration,
};

use tokio::{net::UdpSocket, time::timeout};

pub(crate) struct Discovery {
    port: u16,
    automatic: bool,
    fallback: Option<LanFallback>,
    // Shared only inside one owner route. No credentials, grants or sessions.
    active: Mutex<Option<SocketAddr>>,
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
async fn head(
    client: &PqcMtlsClient,
    server: &mut ActiveUpstream,
    path: &str,
) -> Option<http::HeaderMap> {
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
    (res.status() == StatusCode::NO_CONTENT).then(|| res.into_parts().0.headers)
}

async fn advertised(client: &PqcMtlsClient, server: &mut ActiveUpstream) -> Option<SocketAddr> {
    let headers = head(client, server, "/internal/agent/lan").await?;
    let mut values = headers.get_all("x-prism-lan").iter();
    let address = values.next()?.to_str().ok()?.parse().ok()?;
    values.next().is_none().then_some(address)
}

/// Match canonical names and aliases locally. Never use getaddrinfo here:
/// the name must stay on this desktop and cannot expand to a set of peers.
fn hosts_ipv4(contents: &[u8], alias: &str) -> Option<Ipv4Addr> {
    let alias = alias.strip_suffix('.').unwrap_or(alias);
    let mut matched = None;
    for line in contents.split(|&b| b == b'\n') {
        let record = line.split(|&b| b == b'#').next()?;
        let Ok(record) = std::str::from_utf8(record) else {
            continue;
        };
        let mut fields = record.split_ascii_whitespace();
        let Some(ip) = fields
            .next()
            .and_then(|value| value.parse::<Ipv4Addr>().ok())
        else {
            continue;
        };
        if fields.any(|name| {
            name.strip_suffix('.')
                .unwrap_or(name)
                .eq_ignore_ascii_case(alias)
        }) {
            if !ip.is_private() || matched.is_some_and(|old| old != ip) {
                return None;
            }
            matched = Some(ip);
        }
    }
    matched
}

impl Discovery {
    pub fn new(port: u16, automatic: bool, fallback: Option<LanFallback>) -> Self {
        Self {
            port,
            automatic,
            fallback,
            active: Mutex::new(None),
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

    // This read-only client has no ADB forward, viewer target publisher or
    // MCP session. Never populate the live route's cache or wait on its dial.
    pub(super) async fn check(&self, config: &crate::ProxyConfig) -> LanCheck {
        let Ok(client) = PqcMtlsClient::new(config.clone(), crate::ClientRole::Readonly, false)
        else {
            return LanCheck::Unverified;
        };
        let mut server = if self.has_fallback() {
            // An announcement must not mask a stale manually configured address.
            let Some(addr) = self.fallback_address().await else {
                return LanCheck::Alias;
            };
            if !lan::interfaces().is_ok_and(|links| on_link(&links, self.port, addr)) {
                return LanCheck::OffLink;
            }
            match timeout(
                Duration::from_millis(1500),
                client.handshake(&addr.to_string()),
            )
            .await
            {
                Ok(Ok(server)) => server,
                Ok(Err(e)) if e.is::<crate::DialFailure>() => return LanCheck::Unverified,
                _ => return LanCheck::Unreachable,
            }
        } else if self.automatic {
            // Use only a still-verifiable ADB hint or a fresh announcement.
            let isolated = Self::new(self.port, true, None);
            *isolated.forwarded_hint.lock() = *self.forwarded_hint.lock();
            let Ok(Ok(mut server)) =
                timeout(Duration::from_secs(5), isolated.discover(&client, None)).await
            else {
                return LanCheck::NoAdvertisement;
            };
            if advertised(&client, &mut server).await != Some(server.target.addr) {
                return LanCheck::NoAdvertisement;
            }
            server
        } else {
            return LanCheck::Unchecked;
        };
        // A TCP connection or the client's side of the TLS handshake alone
        // cannot establish that the phone accepts this read-only identity.
        if head(&client, &mut server, "/internal/identity")
            .await
            .is_some()
        {
            LanCheck::Verified
        } else {
            LanCheck::Unverified
        }
    }

    async fn fallback_address(&self) -> Option<SocketAddr> {
        let ip = match self.fallback.as_ref()? {
            LanFallback::Address(ip) => *ip,
            LanFallback::Alias(name) => {
                hosts_ipv4(&tokio::fs::read("/etc/hosts").await.ok()?, name)?
            }
        };
        Some(SocketAddr::from((ip, self.port)))
    }

    pub fn active(&self) -> Option<SocketAddr> {
        *self.active.lock()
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
        *self.active.lock() = Some(addr);
        Ok(upstream)
    }

    pub(crate) async fn dial(&self, client: &PqcMtlsClient) -> Result<ActiveUpstream> {
        // USB/explicit transport first. A live session is never moved merely
        // because a different transport became available.
        let mapped = match &client.forward {
            Some(forward) => forward.ensure().await.ok(),
            None => None,
        };
        let preferred = if client.forward.is_some() {
            mapped.as_ref().map(|m| m.addr)
        } else {
            client.config.target_addr.parse().ok()
        };
        if let Some(addr) = preferred
            && let Ok(mut upstream) = self.try_address(client, addr, false).await
        {
            if let Some(mapped) = mapped {
                upstream.target.path = LinkPath::Adb(mapped.link);
            }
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
        let fallback = self.fallback_address().await;
        let links = lan::interfaces()?;
        let hint = *self.forwarded_hint.lock();
        // A hosts edit or deletion must take effect on the next dial. An
        // independently enabled USB hint or fresh announcement can still work.
        let cached = self
            .active()
            .filter(|_| !matches!(self.fallback, Some(LanFallback::Alias(_))));
        let mut tried = Vec::<Ipv4Addr>::new();
        for addr in [cached, fallback, hint].into_iter().flatten() {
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
            let from_forward = Some(addr) == hint && Some(addr) != fallback;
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
