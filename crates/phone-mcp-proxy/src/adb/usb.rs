//! Owner-enabled USB preference for one already enrolled Gateway route.
//! ADB identifiers only select transports. The pinned read-only client proves
//! the device identity before a new forward is made available to any caller.
use super::{Mapping, MappingTarget, State, adb, mapping};
use crate::{ProxyConfig, gateway::verify_forward};
use anyhow::{Context, Result, ensure};
use phone_mcp_core::desktop::AdbLink;
use std::time::Duration;

pub(crate) struct Preference {
    hardware: String,
    fallback: Option<String>,
    config: ProxyConfig,
}

pub(crate) fn valid_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s != "unknown"
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

// Only use devices the local adb server already knows and has authorized.
// Do not pair, enable wireless debugging or connect to an advertised address.
fn candidates<'a>(list: &'a str, hardware: &str, hint: Option<&str>) -> Vec<&'a str> {
    let mut found = Vec::new();
    for row in list.lines() {
        let mut fields = row.split_ascii_whitespace();
        let Some(serial) = fields.next() else {
            continue;
        };
        if fields.next() != Some("device") {
            continue;
        }
        let usb = fields.any(|v| v.starts_with("usb:"));
        if serial == hardware || AdbLink::classify(serial, usb) == AdbLink::Wireless {
            found.push(serial);
        }
    }
    found.sort_unstable_by_key(|&s| (s != hardware, Some(s) != hint, s));
    found.dedup();
    found
}

async fn same_device(serial: &str, hardware: &str) -> bool {
    adb(Some(serial), &["shell", "-n", "getprop", "ro.serialno"])
        .await
        .is_ok_and(|v| v.trim() == hardware)
}

async fn owned(serial: &str, port: u16, remote: &str) -> Result<Mapping> {
    Ok(mapping(
        &adb(None, &["forward", "--list"]).await?,
        serial,
        &format!("tcp:{port}"),
        remote,
    ))
}

async fn remove(serial: &str, port: u16, remote: &str) -> Result<()> {
    if owned(serial, port, remote).await? == Mapping::Ours {
        adb(
            Some(serial),
            &["forward", "--remove", &format!("tcp:{port}")],
        )
        .await?;
    }
    Ok(())
}

// This command runs in the owner's terminal, separately from the user service.
// Refuse ambiguous USB selection and leave an existing route untouched on error.
pub(crate) async fn verify_attached(config: &ProxyConfig) -> Result<String> {
    let reply = adb(None, &["-d", "get-serialno"])
        .await
        .context("connect one authorized USB phone")?;
    let hardware = reply.trim();
    ensure!(
        valid_id(hardware) && same_device(hardware, hardware).await,
        "cannot verify a stable USB device identifier"
    );
    let binding = Preference::new(hardware.to_owned(), None, config);
    let remote = format!("tcp:{}", config.adb_port);
    let port = binding.create(hardware, None, &remote).await?;
    remove(hardware, port, &remote).await?;
    Ok(hardware.to_owned())
}

impl Preference {
    pub(super) fn new(hardware: String, fallback: Option<String>, config: &ProxyConfig) -> Self {
        Self {
            hardware,
            fallback,
            config: config.clone(),
        }
    }

    async fn select(&self) -> Result<(String, AdbLink)> {
        let list = adb(None, &["devices", "-l"]).await?;
        for serial in candidates(&list, &self.hardware, self.fallback.as_deref()) {
            if same_device(serial, &self.hardware).await {
                return Ok((
                    serial.to_owned(),
                    AdbLink::classify(serial, super::is_usb(&list, serial)),
                ));
            }
        }
        anyhow::bail!("paired phone unavailable over USB or authorized wireless ADB")
    }

    async fn create(&self, serial: &str, reuse: Option<u16>, remote: &str) -> Result<u16> {
        let port = match reuse {
            Some(port) => {
                adb(
                    Some(serial),
                    &["forward", "--no-rebind", &format!("tcp:{port}"), remote],
                )
                .await?;
                port
            }
            None => {
                let reply = adb(Some(serial), &["forward", "tcp:0", remote]).await?;
                let port = reply.trim().parse::<u16>().context("invalid ADB port")?;
                ensure!(port != 0, "zero port from ADB");
                port
            }
        };
        let verified = async {
            ensure!(
                owned(serial, port, remote).await? == Mapping::Ours,
                "unverified ADB mapping"
            );
            verify_forward(self.config.clone(), port).await?;
            ensure!(
                same_device(serial, &self.hardware).await
                    && owned(serial, port, remote).await? == Mapping::Ours,
                "ADB transport changed during verification"
            );
            Ok(port)
        }
        .await;
        if verified.is_err() {
            remove(serial, port, remote).await?;
        }
        verified
    }

    pub(super) async fn ensure(&self, state: &mut State) -> Result<MappingTarget> {
        let (serial, link) = tokio::time::timeout(Duration::from_secs(8), self.select())
            .await
            .context("ADB transport selection timed out")??;
        let remote = format!("tcp:{}", self.config.adb_port);
        let mut remove_old = None;
        let mut reuse = None;
        if let (Some(old), Some(port)) = (&state.serial, state.local) {
            match owned(old, port, &remote).await? {
                Mapping::Ours if old == &serial => {
                    return Ok(MappingTarget {
                        addr: ([127, 0, 0, 1], port).into(),
                        link,
                    });
                }
                Mapping::Ours => remove_old = Some((old, port)),
                Mapping::Absent => reuse = Some(port),
                // The old port was recycled by another route. Leave it alone.
                Mapping::Other => {}
            }
        }
        let port = self.create(&serial, reuse, &remote).await?;
        if let Some((old, previous)) = remove_old
            && let Err(error) = remove(old, previous, &remote).await
        {
            remove(&serial, port, &remote).await?;
            return Err(error);
        }
        state.serial = Some(serial);
        state.local = Some(port);
        Ok(MappingTarget {
            addr: ([127, 0, 0, 1], port).into(),
            link,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_enrolled_usb_device_and_authorized_wireless_transports_are_candidates() {
        let list = "List of devices attached\nother device usb:1-2\n192.0.2.1:1 offline\nphone device usb:1-3\n192.0.2.3:3 device\n192.0.2.2:2 device\nemulator-5554 device\nadb-foo._adb-tls-connect._tcp device\n192.0.2.4:4 unauthorized\n";
        assert_eq!(
            candidates(list, "phone", Some("192.0.2.3:3")),
            [
                "phone",
                "192.0.2.3:3",
                "192.0.2.2:2",
                "adb-foo._adb-tls-connect._tcp"
            ]
        );
        for bad in ["", "unknown", "-d", "a b", "127.0.0.1:1", "foo\n"] {
            assert!(!valid_id(bad));
        }
    }
}
