//! Owner-only routing table. The connector cannot supply a path, key or phone address.
pub(crate) mod editor;
use super::owner_uid;
use crate::{BiometricGate, ClientRole, PqcMtlsClient, ProxyConfig, adb};
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    desktop::LanFallback,
    pqc::{load_certs_pem, sha384},
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{ErrorKind, Write},
    net::{IpAddr, SocketAddr},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    route: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    profile: PathBuf,
    #[serde(default = "owner_uid")]
    client_uid: u32,
    access: Option<ClientRole>,
    transport: Transport,
    serial: Option<String>,
    usb_serial: Option<String>,
    #[serde(default)]
    lan_discovery: bool,
    lan_fallback: Option<LanFallback>,
    #[serde(default)]
    auto_renew: bool,
    #[serde(default)]
    auto_preview: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Adb,
    Direct,
}

pub(super) struct Profile {
    pub name: String,
    pub path: PathBuf,
    pub uid: u32,
    pub access: ClientRole,
    pub config: ProxyConfig,
    pub forward: Option<Arc<adb::Forward>>,
    pub discovery: Option<Arc<super::lan::Discovery>>,
    pub auto_renew: bool,
    pub auto_preview: bool,
    pub gateway_path: PathBuf,
}

pub(super) fn valid_name(name: &str) -> bool {
    (1..=32).contains(&name.len())
        && name.as_bytes()[0].is_ascii_lowercase()
        && !name.ends_with('-')
        && name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn trusted(path: &Path, private: bool) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    let mask = if private { 0o077 } else { 0o022 };
    ensure!(
        meta.is_file() && meta.uid() == owner_uid() && meta.mode() & mask == 0,
        "expected an owner-controlled file, check owner and permissions on {}",
        path.display()
    );
    Ok(())
}

fn validate_transport(cfg: &ProxyConfig, entry: &Entry) -> Result<Option<Arc<adb::Forward>>> {
    let addr: SocketAddr = cfg
        .target_addr
        .parse()
        .context("expected a numeric phone address")?;
    ensure!(addr.port() != 0, "invalid phone port");
    match entry.transport {
        Transport::Adb => {
            ensure!(
                addr.ip().is_loopback() && cfg.adb_port != 0,
                "ADB requires a local profile"
            );
            let serial = entry.serial.clone().or_else(|| cfg.adb_serial.clone());
            if let Some(s) = &serial {
                ensure!(
                    !s.is_empty() && !s.starts_with('-') && !s.contains(char::is_whitespace),
                    "invalid ADB selection"
                );
            }
            if let Some(hardware) = &entry.usb_serial {
                ensure!(adb::usb::valid_id(hardware), "invalid USB selection");
                return Ok(Some(Arc::new(adb::Forward::preferred_usb(
                    hardware.clone(),
                    serial,
                    cfg,
                ))));
            }
            Ok(Some(Arc::new(adb::Forward::managed(serial, cfg.adb_port))))
        }
        Transport::Direct => {
            ensure!(
                entry.serial.is_none() && entry.usb_serial.is_none(),
                "direct connections do not take a serial"
            );
            ensure!(
                addr.ip().is_loopback() || matches!(addr.ip(), IpAddr::V4(ip) if ip.is_private()),
                "direct connections require loopback or a private LAN address"
            );
            Ok(None)
        }
    }
}

impl Profile {
    pub fn endpoints(&self) -> impl Iterator<Item = ClientRole> {
        [ClientRole::Readonly, ClientRole::Act]
            .into_iter()
            .filter(|role| *role == ClientRole::Readonly || self.access.allows_act())
    }

    // Preserve bindings made by the former desktop script, including when
    // two desktop processes start concurrently.
    pub fn bind_uid(&self, create: bool) -> Result<()> {
        let path = self.path.with_file_name("desktop-client.uid");
        if create {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
            {
                Ok(mut f) => {
                    write!(f, "{}", self.uid)?;
                    f.sync_all()?;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        } else if !path.try_exists()? {
            return Ok(());
        }
        trusted(&path, false)?;
        ensure!(
            fs::read_to_string(path)? == self.uid.to_string(),
            "profile for {} is bound to a different Linux account",
            self.name
        );
        Ok(())
    }
}

pub(super) fn load(path: &Path) -> Result<Vec<Profile>> {
    ensure!(
        owner_uid() != 0,
        "run Gateway as the signed-in desktop user"
    );
    trusted(path, true)?;
    let base = path.canonicalize()?;
    let file: FileConfig = toml::from_str(&fs::read_to_string(&base)?)
        .map_err(|_| anyhow::anyhow!("invalid gateway.toml, check [[route]] entries"))?;
    validate(&base, file)
}

fn validate(base: &Path, file: FileConfig) -> Result<Vec<Profile>> {
    let mut names = HashSet::new();
    let mut leaves = HashSet::new();
    let mut routes = Vec::new();
    for entry in file.route {
        ensure!(
            valid_name(&entry.name) && names.insert(entry.name.clone()),
            "invalid or duplicate route name"
        );
        ensure!(entry.client_uid != 0, "root cannot be a Gateway client");
        let path = base
            .parent()
            .unwrap()
            .join(&entry.profile)
            .canonicalize()
            .with_context(|| format!("missing profile for {}", entry.name))?;
        trusted(&path, true)?;
        let dir = path.parent().unwrap();
        let meta = fs::metadata(dir)?;
        ensure!(
            meta.uid() == owner_uid() && meta.mode() & 0o022 == 0,
            "profile directory must belong to the desktop account and not be writable by others"
        );
        let cfg = ProxyConfig::load(&path)
            .map_err(|_| anyhow::anyhow!("invalid profile for {}", entry.name))?;
        let forward = validate_transport(&cfg, &entry)?;
        let access = entry.access.unwrap_or(ClientRole::Readonly);
        let pki = dir.join("pki");
        if entry.client_uid != owner_uid() || entry.auto_renew {
            // Do not export a legacy desktop-owner pairing as a delegated agent.
            ensure!(
                path.file_name().is_some_and(|v| v == "proxy.toml")
                    && pki.join("request.json").is_file()
                    && !pki.join("ca.key").exists()
                    && cfg.ca_cert_path == pki.join("ca-cert.pem")
                    && cfg.readonly_cert_path == pki.join("client-readonly-cert.pem")
                    && cfg.readonly_key_path == pki.join("client-readonly.key")
                    && (!(access.allows_act() || entry.auto_renew)
                        || (cfg.act_cert_path.as_ref() == Some(&pki.join("client-act-cert.pem"))
                            && cfg.act_key_path.as_ref() == Some(&pki.join("client-act.key")))),
                "sharing and renewal require a dedicated phone-issued agent profile"
            );
            if entry.auto_renew {
                trusted(&pki.join("request.json"), true)?;
            }
        }
        let discovery = if entry.lan_discovery || entry.lan_fallback.is_some() {
            let target: SocketAddr = cfg.target_addr.parse()?;
            let port = if target.ip().is_loopback() {
                cfg.adb_port
            } else {
                target.port()
            };
            ensure!(port >= 1024, "invalid LAN port");
            ensure!(
                entry.lan_fallback.as_ref().is_none_or(LanFallback::valid),
                "LAN fallback must be a private IPv4 address or an /etc/hosts alias"
            );
            Some(Arc::new(super::lan::Discovery::new(
                port,
                entry.lan_discovery,
                entry.lan_fallback,
            )))
        } else {
            None
        };
        let profile = Profile {
            name: entry.name,
            uid: entry.client_uid,
            config: cfg,
            path,
            access,
            forward,
            discovery,
            auto_renew: entry.auto_renew,
            auto_preview: entry.auto_preview && access.allows_act(),
            gateway_path: base.to_owned(),
        };
        profile.bind_uid(false)?;
        // Renewal also uses the pair's Act key internally. The exported roles
        // depend only on access, regardless of the renewal setting.
        for role in [ClientRole::Readonly, ClientRole::Act] {
            if role == ClientRole::Act && !profile.auto_renew && !access.allows_act() {
                continue;
            }
            let cfg = &profile.config;
            let (cert, key) = match role {
                ClientRole::Readonly => (&cfg.readonly_cert_path, &cfg.readonly_key_path),
                ClientRole::Act => (
                    cfg.act_cert_path
                        .as_ref()
                        .context("missing Act certificate")?,
                    cfg.act_key_path.as_ref().context("missing Act key")?,
                ),
            };
            trusted(key, true)?;
            trusted(cert, false)?;
            let chain = load_certs_pem(&fs::read(cert)?)?;
            ensure!(
                leaves.insert(sha384(
                    chain.first().context("empty agent certificate")?.as_ref()
                )),
                "each route needs its own agent profile"
            );
            // Check key material and the server pin before publishing any route.
            PqcMtlsClient::new(
                cfg.clone(),
                role,
                false,
                Arc::new(BiometricGate::new(true, Duration::ZERO)),
            )?;
        }
        routes.push(profile);
    }
    Ok(routes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn private_routes_cannot_be_replaced_by_symlinks_or_shared_files() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("gateway.toml");
        phone_mcp_core::pqc::write_secret_file(&config, b"").unwrap();
        assert!(trusted(&config, true).is_ok());
        let alias = dir.path().join("alias");
        symlink(&config, &alias).unwrap();
        assert!(trusted(&alias, true).is_err());
        fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(trusted(&config, true).is_err());
        fs::set_permissions(&config, fs::Permissions::from_mode(0o620)).unwrap();
        assert!(trusted(&config, false).is_err());
    }

    #[test]
    fn default_access_is_read_only_and_unknown_fields_fail() {
        let raw = "name = 'desk'\nprofile = 'proxy.toml'\ntransport = 'direct'\n";
        let entry: Entry = toml::from_str(raw).unwrap();
        assert_eq!(entry.client_uid, owner_uid());
        assert!(!entry.auto_renew);
        assert_eq!(
            entry.access.unwrap_or(ClientRole::Readonly),
            ClientRole::Readonly
        );
        assert!(toml::from_str::<Entry>(&format!("{raw}no_biometric = true")).is_err());
    }
}
