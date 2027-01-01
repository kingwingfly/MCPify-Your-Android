//! One owner decision, one saved Android Wi-Fi profile, this daemon lifetime.
//! Only the signed Manager receives a short-lived review handle. The monitor
//! cannot enable LAN, choose its port, enable discovery or transfer a session.
use crate::state::DaemonState;
use anyhow::{Context, Result, ensure};
use phone_mcp_core::pqc::{hex_encode, parse_sha384_hex, random_bytes};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::{Child, ChildStdout, Command},
    time::{Instant, timeout},
};
use tokio_util::sync::CancellationToken;

const REVIEW_TTL: Duration = Duration::from_secs(90);
const START: Duration = Duration::from_secs(4);
const HEARTBEAT: Duration = Duration::from_secs(9);

#[derive(Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Association {
    profile: String,
    net: u64,
    index: u32,
    ip: Ipv4Addr,
}

impl Association {
    fn address(&self, state: &DaemonState) -> Option<SocketAddrV4> {
        let base = state.config.listen_addr.parse::<SocketAddrV4>().ok()?;
        let addr = SocketAddrV4::new(self.ip, base.port());
        let iface = super::selected(addr, base, &phone_mcp_core::lan::interfaces().ok()?).ok()?;
        (iface.index() == self.index).then_some(addr)
    }
}

struct Review {
    network: Association,
    token: String,
    until: Instant,
}

#[derive(Default)]
pub(crate) struct Policy {
    generation: u64,
    review: Option<Review>,
    active: Option<Arc<CancellationToken>>,
}

impl Policy {
    pub(crate) fn armed(&self) -> bool {
        self.active.is_some()
    }

    fn owns(&self, lease: &Arc<CancellationToken>) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| Arc::ptr_eq(active, lease))
    }

    pub(super) fn invalidate_review(&mut self) -> u64 {
        self.review = None;
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn consume(&mut self, token: &str) -> Result<Association> {
        let review = self.review.as_ref().context("WIFI_CHANGED")?;
        ensure!(
            !self.armed() && review.token == token && Instant::now() < review.until,
            "WIFI_CHANGED"
        );
        Ok(self.review.take().unwrap().network)
    }
}

// Binding an IP alone would let packets arriving over another interface
// reach the listener on a multi-homed phone. Fail closed if pinning fails.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn pin_interface(socket: &impl AsRawFd, index: u32) -> Result<()> {
    ensure!(index > 0 && index <= i32::MAX as u32, "WIFI_UNAVAILABLE");
    // Query on the actual IPv4 socket. Shell cannot use musl's AF_UNIX
    // if_indextoname on Android. SAFETY: The kernel fills the name in the
    // live ifreq buffer and setsockopt copies it before the socket is bound.
    let success = unsafe {
        let mut req: libc::ifreq = std::mem::zeroed();
        req.ifr_ifru.ifru_ifindex = index as i32;
        libc::ioctl(socket.as_raw_fd(), libc::SIOCGIFNAME as _, &mut req) == 0
            && req.ifr_name[0] != 0
            && libc::setsockopt(
                socket.as_raw_fd(),
                libc::SOL_SOCKET,
                libc::SO_BINDTODEVICE,
                req.ifr_name.as_ptr().cast(),
                req.ifr_name.len() as libc::socklen_t,
            ) == 0
    };
    ensure!(success, "WIFI_UNAVAILABLE");
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn pin_interface(_: &impl AsRawFd, _: u32) -> Result<()> {
    anyhow::bail!("WIFI_UNAVAILABLE")
}

struct Watcher {
    _child: Child,
    output: BufReader<ChildStdout>,
    line: Vec<u8>,
}

impl Watcher {
    fn spawn(state: &DaemonState, mode: &'static str) -> Result<Self> {
        let dex = &state.paths.shell_helper_dex_path;
        crate::sys_unix::validate_readonly_dex_file(
            dex,
            Some(crate::peer_cert::owner_uid(state.mode)),
        )?;
        let mut child = Command::new("/system/bin/app_process64")
            .env("CLASSPATH", dex)
            .args(["/system/bin", "io.local.phonemcp.WifiWatch", mode])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let output = BufReader::new(child.stdout.take().context("WIFI_UNAVAILABLE")?);
        Ok(Self {
            _child: child,
            output,
            line: Vec::new(),
        })
    }

    async fn next(&mut self) -> Result<Option<Association>> {
        // read_until can be cancelled when the unlock check completes.
        // Keep partial records across polls and cap the entire record.
        (&mut self.output)
            .take((256 - self.line.len()) as u64)
            .read_until(b'\n', &mut self.line)
            .await?;
        let network = parse(&self.line)?;
        self.line.clear();
        Ok(network)
    }
}

fn parse(line: &[u8]) -> Result<Option<Association>> {
    ensure!(
        line.len() <= 256 && line.ends_with(b"\n"),
        "WIFI_UNAVAILABLE"
    );
    let network: Option<Association> = serde_json::from_slice(line)?;
    if let Some(s) = &network {
        ensure!(
            s.net != 0
                && s.index != 0
                && s.ip.is_private()
                && s.profile.len() == 96
                && parse_sha384_hex(&s.profile).is_ok(),
            "WIFI_UNAVAILABLE"
        );
    }
    Ok(network)
}

pub(crate) async fn inspect(state: &DaemonState) -> Result<Value> {
    let generation = {
        let mut policy = state.wifi.lock();
        ensure!(
            !policy.armed() && state.lan.borrow().is_none(),
            "LAN_ALREADY_ACTIVE"
        );
        policy.invalidate_review()
    };
    let network = async { Watcher::spawn(state, "check")?.next().await };
    let Some(network) = timeout(START, network)
        .await
        .ok()
        .and_then(Result::ok)
        .flatten()
    else {
        return Ok(json!({}));
    };
    let Some(address) = network.address(state) else {
        return Ok(json!({}));
    };
    ensure!(!crate::gate::probe_keyguard_locked().await, "PHONE_LOCKED");
    let token = hex_encode(random_bytes::<16>()?.as_ref());
    let mut policy = state.wifi.lock();
    ensure!(
        !policy.armed() && state.lan.borrow().is_none(),
        "LAN_ALREADY_ACTIVE"
    );
    ensure!(generation == policy.generation, "WIFI_CHANGED");
    let response = json!({"address":address,"review":token});
    policy.review = Some(Review {
        network,
        token,
        until: Instant::now() + REVIEW_TTL,
    });
    Ok(response)
}

/// The owner holds lan_changes for the full operation, including initial bind.
pub(crate) async fn arm(
    state: &DaemonState,
    addr: SocketAddrV4,
    discover: bool,
    token: &str,
) -> Result<()> {
    ensure!(state.lan.borrow().is_none(), "LAN_ALREADY_ACTIVE");
    let reviewed = state.wifi.lock().consume(token)?;
    let mut watcher = Watcher::spawn(state, "watch").context("WIFI_UNAVAILABLE")?;
    let first = timeout(START, watcher.next())
        .await
        .context("WIFI_UNAVAILABLE")?
        .context("WIFI_UNAVAILABLE")?
        .context("WIFI_CHANGED")?;
    ensure!(first == reviewed, "WIFI_CHANGED");
    // Subscribe before checking the lock. Consume any association changes
    // queued during the check before allowing the first publication.
    let unlock = async {
        tokio::time::sleep(Duration::from_millis(150)).await;
        crate::gate::probe_keyguard_locked().await
    };
    tokio::pin!(unlock);
    loop {
        tokio::select! {
            biased;
            update = watcher.next() => ensure!(
                update.context("WIFI_UNAVAILABLE")?.as_ref() == Some(&first),
                "WIFI_CHANGED"
            ),
            locked = &mut unlock => {
                ensure!(!locked, "PHONE_LOCKED");
                break;
            }
        }
    }
    ensure!(first.address(state) == Some(addr), "WIFI_CHANGED");
    let lease = Arc::new(CancellationToken::new());
    {
        let mut policy = state.wifi.lock();
        super::publish(state, addr, discover, Some(first.index), true)?;
        policy.active = Some(lease.clone());
    }
    let state = state.clone();
    tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = lease.cancelled() => {}
            _ = follow(&state, &lease, &mut watcher, first, discover) => {}
        }
        // A failed helper or a late EOF from a previous generation cannot
        // leave a listener active or tear down a replacement.
        retire(&state, &lease);
    });
    Ok(())
}

fn retire(state: &DaemonState, lease: &Arc<CancellationToken>) {
    let mut policy = state.wifi.lock();
    if policy.owns(lease) {
        policy.active = None;
        state.lan.send_replace(None);
    }
}

pub(crate) fn stop(state: &DaemonState) {
    let mut policy = state.wifi.lock();
    policy.invalidate_review();
    if let Some(lease) = policy.active.take() {
        lease.cancel();
    }
    state.lan.send_replace(None);
}

// During an unlock check, the next network event takes priority. A change
// of Android network handle invalidates old sessions even on the same IP.
async fn follow(
    state: &DaemonState,
    lease: &Arc<CancellationToken>,
    watcher: &mut Watcher,
    first: Association,
    discover: bool,
) -> Result<()> {
    let profile = first.profile.clone();
    let mut previous = Some(first);
    let mut event = timeout(HEARTBEAT, watcher.next()).await??;
    loop {
        let may_resume = update(state, lease, &profile, &mut previous, event)?;
        let next = timeout(HEARTBEAT, watcher.next());
        tokio::pin!(next);
        event = if may_resume {
            tokio::select! {
                biased;
                value = &mut next => value??,
                _ = resume(state, lease, previous.as_ref().unwrap(), discover) => next.await??,
            }
        } else {
            next.await??
        };
    }
}

fn update(
    state: &DaemonState,
    lease: &Arc<CancellationToken>,
    profile: &str,
    previous: &mut Option<Association>,
    event: Option<Association>,
) -> Result<bool> {
    let candidate = event.filter(|s| s.profile == profile && s.address(state).is_some());
    let policy = state.wifi.lock();
    ensure!(policy.owns(lease), "WIFI_STOPPED");
    if candidate.is_none() || candidate != *previous {
        state.lan.send_if_modified(|slot| slot.take().is_some());
    }
    *previous = candidate;
    Ok(previous.is_some() && state.lan.borrow().is_none())
}

async fn resume(
    state: &DaemonState,
    lease: &Arc<CancellationToken>,
    network: &Association,
    discover: bool,
) {
    tokio::time::sleep(Duration::from_millis(350)).await;
    if crate::gate::probe_keyguard_locked().await {
        return;
    }
    restore(state, lease, network, discover);
}

fn restore(
    state: &DaemonState,
    lease: &Arc<CancellationToken>,
    network: &Association,
    discover: bool,
) {
    let Ok(_change) = state.lan_changes.try_lock() else {
        return;
    };
    let policy = state.wifi.lock();
    let inactive = state.lan.borrow().is_none();
    if policy.owns(lease)
        && inactive
        && let Some(addr) = network.address(state)
    {
        // Retry only this local bind on the next heartbeat. Do not persist a
        // learned address, restore approvals or issue any MCP request.
        let _ = super::publish(state, addr, discover, Some(network.index), false);
    }
}

// Called only from the private Linux network namespace fixture in lan.rs.
#[cfg(all(test, target_os = "linux"))]
pub(super) async fn isolated_roaming(state: &DaemonState, addr: SocketAddrV4) {
    let links = phone_mcp_core::lan::interfaces().unwrap();
    let index = links
        .iter()
        .find(|i| i.address == *addr.ip())
        .unwrap()
        .index();
    let profile = "ab".repeat(48);
    let association = |net| Association {
        profile: profile.clone(),
        net,
        ip: *addr.ip(),
        index,
    };
    let lease = Arc::new(CancellationToken::new());
    state.wifi.lock().active = Some(lease.clone());
    super::publish(state, addr, false, Some(index), true).unwrap();
    let mut last = Some(association(101));
    let update = |last: &mut Option<Association>, event: Option<Association>| {
        update(state, &lease, &profile, last, event).unwrap()
    };
    assert!(!update(&mut last, Some(association(101))));
    assert!(state.lan.borrow().is_some());
    // A new association invalidates old sessions even at the very same address.
    assert!(update(&mut last, Some(association(102))));
    assert!(state.lan.borrow().is_none());
    restore(state, &lease, last.as_ref().unwrap(), false);
    assert!(state.lan.borrow().is_some());
    // A different saved profile on the same interface must never resume.
    assert!(!update(
        &mut last,
        Some(Association {
            profile: "cd".repeat(48),
            ..association(103)
        })
    ));
    assert!(state.lan.borrow().is_none());
    assert!(super::enable(state, addr, false).await.is_err());
    assert!(!update(
        &mut last,
        Some(Association {
            index: index + 1,
            ..association(104)
        })
    ));
    let changed = SocketAddrV4::new(Ipv4Addr::new(10, 96, 40, 4), addr.port());
    assert!(update(
        &mut last,
        Some(Association {
            ip: *changed.ip(),
            ..association(105)
        })
    ));
    {
        let _busy = state.lan_changes.lock().await;
        restore(state, &lease, last.as_ref().unwrap(), false);
        assert!(state.lan.borrow().is_none());
    }
    restore(state, &lease, last.as_ref().unwrap(), false);
    assert_eq!(state.lan.borrow().as_ref().unwrap().addr, changed);
    assert!(!state.lan.borrow().as_ref().unwrap().discoverable());
    assert_eq!(
        std::fs::read_to_string(state.paths.data_dir.join("last-lan.txt")).unwrap(),
        addr.to_string()
    );
    assert!(!update(&mut last, None));
    assert!(state.lan.borrow().is_none());
    assert!(update(&mut last, Some(association(106))));
    stop(state);
    assert!(lease.is_cancelled());
    restore(state, &lease, last.as_ref().unwrap(), false);
    assert!(state.lan.borrow().is_none());
    let replacement = Arc::new(CancellationToken::new());
    state.wifi.lock().active = Some(replacement.clone());
    super::publish(state, addr, true, Some(index), true).unwrap();
    retire(state, &lease);
    assert!(self::update(state, &lease, &profile, &mut last, None).is_err());
    assert!(state.lan.borrow().as_ref().unwrap().discoverable());
    retire(state, &replacement);
    assert!(state.lan.borrow().is_none() && !state.wifi.lock().armed());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn review() -> Review {
        Review {
            network: Association {
                profile: "ab".repeat(48),
                net: 100,
                index: 5,
                ip: Ipv4Addr::new(192, 168, 5, 14),
            },
            token: "review".to_string(),
            until: Instant::now() + REVIEW_TTL,
        }
    }

    #[test]
    fn only_current_unexpired_review_can_be_used_once() {
        let mut policy = Policy::default();
        assert!(!policy.armed());
        assert!(policy.consume("review").is_err());
        policy.review = Some(review());
        assert!(policy.consume("other").is_err());
        assert_eq!(policy.consume("review").unwrap().net, 100);
        assert!(policy.consume("review").is_err());
        policy.review = Some(Review {
            until: Instant::now(),
            ..review()
        });
        assert!(policy.consume("review").is_err());
        policy.review = Some(review());
        let generation = policy.generation;
        policy.invalidate_review();
        assert_ne!(policy.generation, generation);
        assert!(policy.consume("review").is_err());
    }

    #[test]
    fn missing_or_malformed_wifi_identity_is_unusable() {
        let mut valid = json!({"net":100,"ip":"192.168.5.14","index":5,"profile":"ab".repeat(48)});
        let record = |obj: &Value| parse(format!("{obj}\n").as_bytes());
        assert!(
            record(&valid)
                .unwrap()
                .is_some_and(|v| v == review().network)
        );
        assert!(record(&Value::Null).unwrap().is_none());
        for (field, value) in [
            ("net", json!(0)),
            ("index", json!(0)),
            ("net", json!(-5)),
            ("ip", json!("127.0.0.1")),
            ("ip", json!("192.0.2.14")),
            ("ip", json!("::1")),
            ("profile", json!("zz".repeat(48))),
            ("profile", json!("ab")),
            ("extra", json!(true)),
        ] {
            let mut bad = valid.clone();
            bad[field] = value;
            assert!(record(&bad).is_err());
        }
        assert!(parse(valid.to_string().as_bytes()).is_err());
        assert!(parse(b"").is_err());
        assert!(parse(format!("null{}\n", " ".repeat(256)).as_bytes()).is_err());
        valid.as_object_mut().unwrap().remove("profile");
        assert!(record(&valid).is_err());
    }
}
