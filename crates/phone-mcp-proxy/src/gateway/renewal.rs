//! Renew only an idle route. The owner opts in on this desktop and on the
//! phone. Even for USB, the helper uses pinned, signed Act, never ADB shell.
use super::{Profile, Route};
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    config::ProxyConfig,
    enrollment::{certificate_expiry, renewal_due},
};
use std::{
    fs,
    process::Stdio,
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::AsyncWriteExt,
    process::Command,
    sync::{RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::{Instant, sleep, timeout},
};
use tracing::{info, warn};

const CHECK_INTERVAL: Duration = Duration::from_secs(3600);
const IDLE_CHECK: Duration = Duration::from_secs(300);

#[derive(Default)]
pub(super) struct Schedule(RwLock<Option<Instant>>);

impl Schedule {
    /// Panel operations can share the current pair with a live session. Do
    /// not start a renewal or wait for one in the desktop control loop.
    pub fn try_read(&self) -> Result<RwLockReadGuard<'_, Option<Instant>>> {
        self.0
            .try_read()
            .context("certificate rotation in progress")
    }

    pub async fn open(&self, route: &Route) -> Option<RwLockReadGuard<'_, Option<Instant>>> {
        if !route.profile.auto_renew {
            return None;
        }
        if let Ok(mut next) = self.0.try_write() {
            check(route, &mut next).await;
            Some(RwLockWriteGuard::downgrade(next))
        } else {
            Some(self.0.read().await)
        }
    }

    pub async fn run(&self, route: &Route) -> Result<()> {
        loop {
            if let Ok(mut next) = self.0.try_write() {
                check(route, &mut next).await;
            }
            sleep(IDLE_CHECK).await;
        }
    }
}

async fn check(route: &Route, next: &mut Option<Instant>) {
    if next.is_some_and(|at| at > Instant::now()) {
        return;
    }
    if let Some(Some(viewer)) = route.preview.get()
        && viewer.is_viewer_running().await
    {
        return;
    }
    let profile = &route.profile;
    let delay = match sync(profile).await {
        Ok(()) => CHECK_INTERVAL,
        Err(_) => {
            warn!(route = %profile.name,
                "Renewal unavailable. Check the phone, its renewal setting and the local profile.");
            IDLE_CHECK
        }
    };
    *next = Some(Instant::now() + delay);
}

async fn sync(profile: &Profile) -> Result<()> {
    let cfg = &profile.config;
    let expiry = certificate_expiry(&fs::read(&cfg.readonly_cert_path)?)?.min(certificate_expiry(
        &fs::read(cfg.act_cert_path.as_ref().context("missing Act")?)?,
    )?);
    if !renewal_due(expiry) {
        return Ok(());
    }
    if expiry <= SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() as i64 {
        warn!(route = %profile.name, "Certificate expired. Register a new agent.");
        return Ok(());
    }
    let pki = profile.path.with_file_name("pki");
    if pki.join("renewal.pending").try_exists()? {
        warn!(route = %profile.name, "Previous renewal outcome unknown. Verify the current grant on the phone.");
        return Ok(());
    }
    ensure!(ProxyConfig::load(&profile.path)? == *cfg, "profile changed");
    let mut cmd = Command::new(std::env::current_exe()?.with_file_name("phone-mcp-ctl"));
    cmd.arg("--pki-dir").arg(&pki).args(["agent", "sync"]);
    let target = if profile.discovery.is_some() {
        Some(
            timeout(
                Duration::from_secs(20),
                super::observe::verify_route(profile),
            )
            .await??,
        )
    } else if let Some(forward) = &profile.forward {
        Some(forward.ensure().await?.addr)
    } else {
        None
    };
    let mut hint = None;
    if let Some(addr) = target {
        if addr.ip().is_loopback() && profile.forward.is_some() {
            cmd.arg("--forwarded-port").arg(addr.port().to_string());
        } else if let std::net::IpAddr::V4(ip) = addr.ip()
            && ip.is_private()
        {
            cmd.arg("--lan-ip-stdin");
            hint = Some(ip.octets());
        }
    }
    // Pass only the four address octets through a private pipe. The helper
    // locks the PKI, checks the configured port and verifies the pinned server.
    let mut child = cmd
        .stdin(if hint.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    if let Some(bytes) = hint {
        child
            .stdin
            .take()
            .context("missing renewal pipe")?
            .write_all(&bytes)
            .await?;
    }
    let status = timeout(Duration::from_secs(16), child.wait()).await??;
    ensure!(status.success(), "agent sync failed");
    info!(route = %profile.name, "Paired identity certificates synchronized");
    Ok(())
}
