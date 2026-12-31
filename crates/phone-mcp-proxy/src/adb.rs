//! A managed gateway route owns a dynamically allocated ADB forward. The
//! legacy single-device CLI keeps its fixed port and may reuse a matching one.
use anyhow::{Context, Result, ensure};
use phone_mcp_core::config::ProxyConfig;
use std::{net::SocketAddr, process::Stdio, sync::Arc, time::Duration};
use tokio::{process::Command, sync::Mutex};

#[cfg(target_os = "linux")]
pub(crate) mod usb;

pub(crate) struct Forward {
    remote: u16,
    #[cfg(target_os = "linux")]
    dynamic: bool,
    #[cfg(target_os = "linux")]
    preferred: Option<Arc<usb::Preference>>,
    state: Arc<Mutex<State>>,
}

// Capture the link while the mapping is locked. A subsequent dial may
// replace the very same loopback port with a different ADB transport.
pub(crate) struct MappingTarget {
    pub addr: SocketAddr,
    #[cfg(target_os = "linux")]
    pub link: phone_mcp_core::desktop::AdbLink,
}

struct State {
    serial: Option<String>,
    local: Option<u16>,
}

async fn adb(serial: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("adb");
    if let Some(serial) = serial {
        cmd.arg("-s").arg(serial);
    }
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        cmd.args(args)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("ADB timed out")?
    .context("could not start ADB")?;
    // adb diagnostics can include device serials.
    ensure!(
        result.status.success(),
        "ADB unavailable. Check the selected device and its authorization"
    );
    String::from_utf8(result.stdout).context("invalid ADB reply")
}

#[derive(Debug, PartialEq)]
enum Mapping {
    Ours,
    Other,
    Absent,
}

fn mapping(list: &str, serial: &str, local: &str, remote: &str) -> Mapping {
    for line in list.lines() {
        let mut parts = line.split_ascii_whitespace();
        let owner = parts.next();
        if parts.next() == Some(local) {
            return if owner == Some(serial) && parts.next() == Some(remote) {
                Mapping::Ours
            } else {
                Mapping::Other
            };
        }
    }
    Mapping::Absent
}

#[cfg(target_os = "linux")]
async fn classify(serial: &str) -> phone_mcp_core::desktop::AdbLink {
    use phone_mcp_core::desktop::AdbLink;
    let link = AdbLink::classify(serial, false);
    if link != AdbLink::Unknown {
        return link;
    }
    // A bare serial does not prove USB. This optional label must never
    // prevent connecting to a valid mapping.
    let usb = tokio::time::timeout(Duration::from_millis(500), adb(None, &["devices", "-l"]))
        .await
        .ok()
        .and_then(Result::ok)
        .is_some_and(|list| is_usb(&list, serial));
    AdbLink::classify(serial, usb)
}

#[cfg(target_os = "linux")]
fn is_usb(list: &str, serial: &str) -> bool {
    list.lines().any(|row| {
        let mut fields = row.split_ascii_whitespace();
        fields.next() == Some(serial)
            && fields.next() == Some("device")
            && fields.any(|f| f.starts_with("usb:"))
    })
}

impl Forward {
    pub(crate) fn fixed(cfg: &ProxyConfig) -> Result<Self> {
        let target = cfg
            .target_addr
            .parse::<SocketAddr>()
            .context("ADB needs a loopback target")?;
        ensure!(
            target.ip().is_loopback() && target.port() != 0 && cfg.adb_port != 0,
            "invalid ADB endpoint"
        );
        Ok(Self {
            remote: cfg.adb_port,
            #[cfg(target_os = "linux")]
            dynamic: false,
            #[cfg(target_os = "linux")]
            preferred: None,
            state: Arc::new(Mutex::new(State {
                serial: cfg.adb_serial.clone(),
                local: Some(target.port()),
            })),
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn managed(serial: Option<String>, remote: u16) -> Self {
        Self {
            remote,
            dynamic: true,
            preferred: None,
            state: Arc::new(Mutex::new(State {
                serial,
                local: None,
            })),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn preferred_usb(
        hardware: String,
        fallback: Option<String>,
        config: &ProxyConfig,
    ) -> Self {
        let mut forward = Self::managed(None, config.adb_port);
        forward.preferred = Some(Arc::new(usb::Preference::new(hardware, fallback, config)));
        forward
    }

    // Serialize only adb operations on this route. Never rebind a listener
    // belonging to another phone, another service, or a different Gateway.
    pub(crate) async fn ensure(&self) -> Result<MappingTarget> {
        #[cfg(target_os = "linux")]
        if let Some(preferred) = &self.preferred {
            // Keep waiting callers cancellable. Only the in-progress update must
            // finish if a probe disconnects, so it can clean up its new mapping.
            let mut state = self.state.clone().lock_owned().await;
            let preferred = preferred.clone();
            return tokio::spawn(async move { preferred.ensure(&mut state).await }).await?;
        }
        let mut state = self.state.lock().await;
        if state.serial.is_none() {
            let response = adb(None, &["get-serialno"]).await?;
            let serial = response.trim();
            ensure!(
                !serial.is_empty() && serial != "unknown" && !serial.contains(char::is_whitespace),
                "select exactly one authorized ADB device"
            );
            state.serial = Some(serial.to_owned());
        }
        let serial = state.serial.as_deref().unwrap();
        let remote = format!("tcp:{}", self.remote);
        let port = if let Some(port) = state.local {
            let local = format!("tcp:{port}");
            match mapping(
                &adb(None, &["forward", "--list"]).await?,
                serial,
                &local,
                &remote,
            ) {
                Mapping::Ours => {}
                Mapping::Other => anyhow::bail!("ADB port already belongs to another route"),
                Mapping::Absent => {
                    adb(Some(serial), &["forward", "--no-rebind", &local, &remote]).await?;
                }
            }
            port
        } else {
            let reply = adb(Some(serial), &["forward", "tcp:0", &remote]).await?;
            let port = reply.trim().parse::<u16>().context("invalid ADB port")?;
            ensure!(port != 0, "zero port from ADB");
            state.local = Some(port);
            port
        };
        Ok(MappingTarget {
            addr: ([127, 0, 0, 1], port).into(),
            #[cfg(target_os = "linux")]
            link: classify(state.serial.as_deref().unwrap()).await,
        })
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn usb_preferred(&self) -> bool {
        self.preferred.is_some()
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn battery(&self) -> Option<(u8, bool)> {
        // Desktop-only telemetry after authenticating the selected phone.
        // Never delegate shell access or include the raw dump in a reply.
        let serial = self.state.lock().await.serial.clone()?;
        let raw = adb(Some(&serial), &["shell", "-n", "dumpsys", "battery"])
            .await
            .ok()?;
        let get = |key: &str| -> Option<u32> {
            raw.lines()
                .find_map(|line| line.trim().strip_prefix(key)?.trim().parse().ok())
        };
        let level = get("level:")?;
        let scale = get("scale:")?;
        if scale == 0 || level > scale {
            return None;
        }
        Some((
            (level.saturating_mul(100) / scale) as u8,
            matches!(get("status:"), Some(2 | 5)),
        ))
    }

    #[cfg(target_os = "linux")]
    pub(crate) async fn close(&self) -> Result<()> {
        if !self.dynamic {
            return Ok(());
        }
        let mut state = self.state.lock().await;
        if let (Some(serial), Some(port)) = (&state.serial, state.local) {
            let local = format!("tcp:{port}");
            let remote = format!("tcp:{}", self.remote);
            let list = adb(None, &["forward", "--list"]).await?;
            if mapping(&list, serial, &local, &remote) == Mapping::Ours {
                adb(Some(serial), &["forward", "--remove", &local]).await?;
            }
            state.local = None;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ownership_includes_remote_port_and_serial() {
        let list = "one tcp:1212 tcp:8765\ntwo tcp:1213 tcp:8765\n";
        let check = |serial, local, remote| mapping(list, serial, local, remote);
        assert_eq!(check("one", "tcp:1212", "tcp:8765"), Mapping::Ours);
        assert_eq!(check("one", "tcp:1213", "tcp:8765"), Mapping::Other);
        assert_eq!(check("one", "tcp:1212", "tcp:1234"), Mapping::Other);
        assert_eq!(check("one", "tcp:121", "tcp:8765"), Mapping::Absent);
    }
}
