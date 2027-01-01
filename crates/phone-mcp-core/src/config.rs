use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::pqc::{hex_encode, write_secret_file};
use crate::types::{CaptureRule, ClientRole, PeerRole, RuntimeMode};

pub const DEFAULT_ROOT_DATA_DIR: &str = "/data/adb/phone_mcpd";
pub const DEFAULT_SHELL_DATA_DIR: &str = "/data/local/tmp/phone_mcpd";
pub const DEFAULT_BRIDGE_PACKAGE: &str = "io.local.phonebridge";
pub const DEFAULT_CAPTURE_PACKAGE: &str = "io.local.phonecapture";
pub const DEFAULT_VDHOST_PACKAGE: &str = "io.local.vdhost";
pub const DEFAULT_BRIDGE_ROOT_SOCK: &str = "/data/user/0/io.local.phonebridge/files/bridge.sock";
pub const DEFAULT_CAPTURE_ROOT_SOCK: &str = "/data/user/0/io.local.phonecapture/files/capture.sock";
pub const DEFAULT_VDHOST_ROOT_SOCK: &str = "/data/user/0/io.local.vdhost/files/vdhost.sock";
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:8765";
pub const DEFAULT_NOROOT_BRIDGE_ADDR: &str = "127.0.0.1:18765";
pub const DEFAULT_NOROOT_CAPTURE_ADDR: &str = "127.0.0.1:18767";
pub const DEFAULT_NOROOT_VDHOST_ADDR: &str = "127.0.0.1:18766";
pub const DEFAULT_SERVER_NAME: &str = "cas.phone-mcp.internal";
pub const DEFAULT_RETENTION_DAYS: u32 = 7;
pub const DEFAULT_MAX_EVENTS: u64 = 50_000;

impl PeerRole {
    pub const fn default_package(self) -> &'static str {
        match self {
            Self::Bridge => DEFAULT_BRIDGE_PACKAGE,
            Self::Capture => DEFAULT_CAPTURE_PACKAGE,
            Self::VdHost => DEFAULT_VDHOST_PACKAGE,
        }
    }

    pub const fn default_root_sock(self) -> &'static str {
        match self {
            Self::Bridge => DEFAULT_BRIDGE_ROOT_SOCK,
            Self::Capture => DEFAULT_CAPTURE_ROOT_SOCK,
            Self::VdHost => DEFAULT_VDHOST_ROOT_SOCK,
        }
    }

    pub const fn default_noroot_addr(self) -> &'static str {
        match self {
            Self::Bridge => DEFAULT_NOROOT_BRIDGE_ADDR,
            Self::Capture => DEFAULT_NOROOT_CAPTURE_ADDR,
            Self::VdHost => DEFAULT_NOROOT_VDHOST_ADDR,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModePaths {
    pub data_dir: PathBuf,
    pub bin_dir: PathBuf,
    pub pki_dir: PathBuf,
    pub db_dir: PathBuf,
    pub tmp_dir: PathBuf,
    pub run_dir: PathBuf,
    pub config_path: PathBuf,
    pub master_key_path: PathBuf,
    pub ca_cert_path: PathBuf,
    pub server_cert_path: PathBuf,
    pub server_key_path: PathBuf,
    pub allowed_clients_path: PathBuf,
    pub rules_path: PathBuf,
    pub health_path: PathBuf,
    pub noroot_secret_path: PathBuf,
    pub noroot_capture_secret_path: PathBuf,
    pub noroot_vdhost_secret_path: PathBuf,
    pub shell_helper_dex_path: PathBuf,
    pub db_path: PathBuf,
}

impl ModePaths {
    pub fn for_mode(mode: RuntimeMode, override_data_dir: Option<&Path>) -> Self {
        let data_dir = match override_data_dir {
            Some(p) => p.to_path_buf(),
            None => match mode {
                RuntimeMode::Root => PathBuf::from(DEFAULT_ROOT_DATA_DIR),
                RuntimeMode::Shell => PathBuf::from(DEFAULT_SHELL_DATA_DIR),
            },
        };
        let bin_dir = data_dir.join("bin");
        let pki_dir = data_dir.join("pki");
        let db_dir = data_dir.join("db");
        let tmp_dir = data_dir.join("tmp");
        let run_dir = data_dir.join("run");
        Self {
            config_path: data_dir.join("config.toml"),
            master_key_path: data_dir.join("master.key"),
            ca_cert_path: pki_dir.join("ca-cert.pem"),
            server_cert_path: pki_dir.join("server-cert.pem"),
            server_key_path: pki_dir.join("server.key"),
            allowed_clients_path: pki_dir.join("allowed_clients.toml"),
            rules_path: data_dir.join("rules.toml"),
            health_path: run_dir.join("health.json"),
            noroot_secret_path: data_dir.join("noroot_ipc.secret"),
            noroot_capture_secret_path: data_dir.join("noroot_capture_ipc.secret"),
            noroot_vdhost_secret_path: data_dir.join("noroot_vdhost_ipc.secret"),
            shell_helper_dex_path: bin_dir.join("shell_helper.dex"),
            db_path: db_dir.join("events.db"),
            data_dir,
            bin_dir,
            pki_dir,
            db_dir,
            tmp_dir,
            run_dir,
        }
    }

    pub fn noroot_secret_for(&self, role: PeerRole) -> &Path {
        match role {
            PeerRole::Bridge => &self.noroot_secret_path,
            PeerRole::Capture => &self.noroot_capture_secret_path,
            PeerRole::VdHost => &self.noroot_vdhost_secret_path,
        }
    }

    pub fn ensure_dirs(&self) -> Result<()> {
        for dir in [
            &self.data_dir,
            &self.bin_dir,
            &self.pki_dir,
            &self.db_dir,
            &self.tmp_dir,
            &self.run_dir,
        ] {
            crate::pqc::create_private_dir_all(dir)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .with_context(|| format!("secure daemon directory {}", dir.display()))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedClientEntry {
    #[serde(default)]
    pub policy: IdentityPolicy,
    /// Current Act fingerprint on both leaves. Unscoped credentials are invalid.
    #[serde(rename = "agent_id")]
    pub act_pin: String,
    /// The original Act pin survives certificate renewal. It never authorizes TLS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub label: String,
    pub sha384: String,
    pub role: ClientRole,
}

/// Managed root peers always resolve legacy policies to phone confirmation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApproval {
    #[default]
    #[serde(alias = "desktop")]
    Client,
    Phone,
    AllowedApps,
    ReadOnly,
    /// Pairing choice, normalized to an explicit closed policy before persistence.
    Disabled,
}

impl AgentApproval {
    /// Only shell deployments can use client elicitation.
    pub fn managed(self, mode: RuntimeMode) -> Self {
        if self == Self::Client && mode == RuntimeMode::Root {
            Self::Phone
        } else {
            self
        }
    }

    pub fn uses_phone(self) -> bool {
        matches!(self, Self::Phone | Self::AllowedApps)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayAccess {
    Off,
    View,
    Control,
}

/// Absent package list inherits the global gates. An explicit empty list allows no apps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permissions: Option<crate::permissions::Permissions>,
    /// Changed by the phone on each policy write, even when a later edit restores
    /// the old permissions. Included in live session and receipt comparisons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    #[serde(default)]
    pub approval: AgentApproval,
    /// Missing only on pre-split policies or when enrolling a device.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_access: Option<DisplayAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acknowledge: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub packages: Option<Vec<String>>,
    #[serde(default)]
    pub auto_renew: bool,
    /// Exact notification thread identifiers selected in the phone Manager.
    /// c = contact, g = legacy marked group only, r = resolved group.
    /// Never store a contact name, group title or raw conversation key here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub shared_threads: Vec<String>,
}

impl IdentityPolicy {
    pub fn revision(&self) -> u64 {
        self.revision.unwrap_or_default()
    }

    pub fn display(&self) -> DisplayAccess {
        self.display_access
            .unwrap_or(if self.approval == AgentApproval::ReadOnly {
                DisplayAccess::View
            } else {
                DisplayAccess::Control
            })
    }

    pub fn can_control(&self) -> bool {
        self.display() == DisplayAccess::Control && self.approval != AgentApproval::ReadOnly
    }

    pub fn can_ack(&self) -> bool {
        // Only existing, unsplit message grants inherit the former Act permission.
        !self.shared_threads.is_empty()
            && self.approval != AgentApproval::ReadOnly
            && self.acknowledge.unwrap_or(self.display_access.is_none())
    }

    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            self.approval != AgentApproval::Disabled,
            "invalid stored approval"
        );
        if let Some(permissions) = &self.permissions {
            permissions.validate(self)?;
        }
        anyhow::ensure!(
            self.approval != AgentApproval::ReadOnly
                || (self.display() != DisplayAccess::Control && self.acknowledge != Some(true)),
            "read-only policy cannot write"
        );
        anyhow::ensure!(
            self.approval != AgentApproval::AllowedApps || self.can_control(),
            "automatic approval requires display control"
        );
        anyhow::ensure!(
            self.acknowledge != Some(true) || !self.shared_threads.is_empty(),
            "progress confirmation requires shared conversations"
        );
        let mut seen = std::collections::HashSet::new();
        anyhow::ensure!(
            self.shared_threads.len() <= 64
                && self.shared_threads.iter().all(|id| {
                    id.len() == 34
                        && matches!(id.as_bytes(), [b'g' | b'c' | b'r', b'_', ..])
                        && id.as_bytes()[2..]
                            .iter()
                            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b))
                        && seen.insert((id.starts_with("c_"), &id[2..]))
                }),
            "invalid or duplicate shared conversation"
        );
        anyhow::ensure!(
            self.approval != AgentApproval::AllowedApps
                || self.packages.as_ref().is_some_and(|p| !p.is_empty()),
            "automatic approval requires an explicit app list"
        );
        if let Some(list) = &self.packages {
            anyhow::ensure!(list.len() <= 64, "too many packages");
            for pkg in list {
                anyhow::ensure!(
                    crate::permissions::valid_package(pkg),
                    "invalid or protected package"
                );
            }
        }
        Ok(())
    }
    pub fn allows(&self, pkg: &str) -> bool {
        self.packages
            .as_ref()
            .is_none_or(|list| list.iter().any(|p| p == pkg))
    }
}

impl AllowedClientEntry {
    pub fn scope(&self) -> &str {
        self.enrollment_id.as_deref().unwrap_or(&self.act_pin)
    }

    pub fn is_current(&self) -> bool {
        self.expires_at
            .is_none_or(|end| time::OffsetDateTime::now_utc().unix_timestamp() < end)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedClients {
    #[serde(
        default,
        skip_serializing_if = "crate::app_catalog::AppCatalog::is_empty"
    )]
    pub app_catalog: crate::app_catalog::AppCatalog,
    #[serde(default)]
    pub clients: Vec<AllowedClientEntry>,
}

impl AllowedClients {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read allowed_clients from {}", path.display()))?;
        let mut parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML in {}", path.display()))?;
        let mut seen = std::collections::HashSet::new();
        let mut scopes = std::collections::HashSet::new();
        let mut labels = std::collections::HashSet::new();
        for c in &mut parsed.clients {
            c.sha384 = c.sha384.trim().to_ascii_lowercase();
            c.policy.validate()?;
            let id = c.act_pin.as_str();
            crate::enrollment::validate_name(&c.label)?;
            crate::pqc::parse_sha384_hex(id)?;
            if let Some(enrollment) = c.enrollment_id.as_deref() {
                crate::pqc::parse_sha384_hex(enrollment)?;
                anyhow::ensure!(c.expires_at.is_some(), "renewal missing expiry");
            }
            crate::pqc::parse_sha384_hex(&c.sha384)?;
            anyhow::ensure!(seen.insert(&c.sha384), "duplicate client certificate");
            if c.role == ClientRole::Act {
                anyhow::ensure!(id == c.sha384, "invalid agent identity binding");
                anyhow::ensure!(
                    scopes.insert(c.scope()) && labels.insert(&c.label),
                    "duplicate agent scope or name"
                );
            }
        }
        for c in &parsed.clients {
            let sibling = parsed
                .clients
                .iter()
                .filter(|other| {
                    other.act_pin == c.act_pin
                        && other.policy == c.policy
                        && other.enrollment_id == c.enrollment_id
                        && other.expires_at == c.expires_at
                        && other.role != c.role
                        && other.label == c.label
                })
                .count();
            anyhow::ensure!(
                sibling == 1,
                "incomplete or ambiguous agent certificate pair"
            );
        }
        parsed.app_catalog.validate(&parsed.clients)?;
        Ok(parsed)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.app_catalog.validate(&self.clients)?;
        let s = toml::to_string_pretty(self)?;
        write_secret_file(path, s.as_bytes())
    }

    pub fn find_by_sha384(&self, fp: &[u8; 48]) -> Option<&AllowedClientEntry> {
        let hex_fp = hex_encode(fp);
        self.clients
            .iter()
            .find(|c| c.is_current() && c.sha384.eq_ignore_ascii_case(&hex_fp))
    }

    /// Insert both leaves together. The current Act pin identifies this pair.
    pub fn add_pair(
        &mut self,
        label: &str,
        reader: &str,
        act: &str,
        policy: IdentityPolicy,
        enrollment_id: Option<String>,
        expires_at: Option<i64>,
    ) {
        for (role, pin) in [(ClientRole::Readonly, reader), (ClientRole::Act, act)] {
            self.clients.push(AllowedClientEntry {
                policy: policy.clone(),
                label: label.to_owned(),
                enrollment_id: enrollment_id.clone(),
                expires_at,
                act_pin: act.to_owned(),
                role,
                sha384: pin.to_owned(),
            });
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RulesFile {
    #[serde(default)]
    pub rules: Vec<CaptureRule>,
}

impl RulesFile {
    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read rules from {}", path.display()))?;
        let parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse rules TOML in {}", path.display()))?;
        Ok(parsed)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let s = toml::to_string_pretty(self)?;
        write_secret_file(path, s.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonConfig {
    #[serde(default = "default_listen_addr")]
    pub listen_addr: String,
    #[serde(default = "default_server_name")]
    pub server_name: String,
    #[serde(default = "default_allowed_hosts")]
    pub allowed_hosts: Vec<String>,
    #[serde(default = "default_bridge_package")]
    pub bridge_package: String,
    #[serde(default = "default_vdhost_package")]
    pub vdhost_package: String,
    #[serde(default = "default_noroot_bridge_addr")]
    pub noroot_bridge_addr: String,
    #[serde(default = "default_noroot_vdhost_addr")]
    pub noroot_vdhost_addr: String,
    #[serde(default = "default_retention_days")]
    pub retention_days: u32,
    #[serde(default = "default_max_events")]
    pub max_events: u64,
}

fn default_listen_addr() -> String {
    DEFAULT_LISTEN_ADDR.to_string()
}
fn default_server_name() -> String {
    DEFAULT_SERVER_NAME.to_string()
}
fn default_allowed_hosts() -> Vec<String> {
    vec![
        DEFAULT_SERVER_NAME.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ]
}
fn default_bridge_package() -> String {
    DEFAULT_BRIDGE_PACKAGE.to_string()
}
fn default_vdhost_package() -> String {
    DEFAULT_VDHOST_PACKAGE.to_string()
}
fn default_noroot_bridge_addr() -> String {
    DEFAULT_NOROOT_BRIDGE_ADDR.to_string()
}
fn default_noroot_vdhost_addr() -> String {
    DEFAULT_NOROOT_VDHOST_ADDR.to_string()
}
fn default_retention_days() -> u32 {
    DEFAULT_RETENTION_DAYS
}
fn default_max_events() -> u64 {
    DEFAULT_MAX_EVENTS
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            listen_addr: default_listen_addr(),
            server_name: default_server_name(),
            allowed_hosts: default_allowed_hosts(),
            bridge_package: default_bridge_package(),
            vdhost_package: default_vdhost_package(),
            noroot_bridge_addr: default_noroot_bridge_addr(),
            noroot_vdhost_addr: default_noroot_vdhost_addr(),
            retention_days: default_retention_days(),
            max_events: default_max_events(),
        }
    }
}

impl DaemonConfig {
    pub fn peer_package(&self, role: PeerRole) -> &str {
        match role {
            PeerRole::Bridge => &self.bridge_package,
            PeerRole::VdHost => &self.vdhost_package,
            PeerRole::Capture => DEFAULT_CAPTURE_PACKAGE,
        }
    }

    pub fn load_or_default(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read daemon config from {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse daemon config in {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let s = toml::to_string_pretty(self)?;
        write_secret_file(path, s.as_bytes())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyConfig {
    pub target_addr: String,
    pub server_name: String,
    pub server_cert_sha384: String,
    pub ca_cert_path: PathBuf,
    pub readonly_cert_path: PathBuf,
    pub readonly_key_path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_cert_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub act_key_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adb_serial: Option<String>,
    #[serde(default = "default_adb_port")]
    pub adb_port: u16,
}

fn default_adb_port() -> u16 {
    8765
}

impl ProxyConfig {
    /// Termux connects to the daemon on this device. Check the actual profile
    /// again at process startup, even if it was valid when exported.
    pub fn load_on_device(path: &Path) -> Result<Self> {
        let cfg = Self::load(path)?;
        anyhow::ensure!(
            cfg.target_addr
                .parse::<std::net::SocketAddrV4>()
                .is_ok_and(|addr| *addr.ip() == std::net::Ipv4Addr::LOCALHOST && addr.port() != 0)
                && cfg.adb_serial.is_none(),
            "--on-device requires a local profile for 127.0.0.1 without an ADB device"
        );
        Ok(cfg)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read proxy config from {}", path.display()))?;
        let cfg: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse proxy config in {}", path.display()))?;
        Ok(cfg)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let s = toml::to_string_pretty(self)?;
        write_secret_file(path, s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_phone_profiles_must_stay_on_loopback() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("proxy.toml");
        let base = "server_name='local'\nserver_cert_sha384='test'\nca_cert_path='ca'\nreadonly_cert_path='cert'\nreadonly_key_path='key'\n";
        for (target, valid) in [
            ("127.0.0.1:8765", true),
            ("127.0.0.1:0", false),
            ("192.168.0.4:8765", false),
            ("localhost:8765", false),
            ("127.0.0.1:8765'\nadb_serial='demo", false),
        ] {
            std::fs::write(&file, format!("{base}target_addr='{target}'\n")).unwrap();
            assert_eq!(ProxyConfig::load_on_device(&file).is_ok(), valid);
        }
    }

    #[test]
    fn allowlist_rejects_unscoped_and_unpaired_certificates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("allowed_clients.toml");
        let mut allowed = AllowedClients::default();
        allowed.add_pair(
            "test",
            &"ab".repeat(48),
            &"cd".repeat(48),
            Default::default(),
            None,
            None,
        );
        allowed.save(&path).unwrap();
        assert_eq!(
            AllowedClients::load(&path).unwrap().clients,
            allowed.clients
        );
        let unscoped = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .filter(|line| !line.starts_with("agent_id"))
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, unscoped).unwrap();
        assert!(AllowedClients::load(&path).is_err());
        allowed.clients.pop();
        allowed.save(&path).unwrap();
        assert!(AllowedClients::load(&path).is_err());
    }

    #[test]
    fn legacy_access_never_enables_an_extra_capability() {
        for mode in ["desktop", "phone", "read_only"] {
            let legacy: IdentityPolicy = serde_json::from_value(serde_json::json!({
                "approval": mode, "shared_threads":[format!("r_{}", "f".repeat(32))]
            }))
            .unwrap();
            assert_eq!(legacy.can_ack(), mode != "read_only");
            assert_eq!(legacy.can_control(), mode != "read_only");
            if mode == "desktop" {
                assert_eq!(
                    legacy.approval.managed(RuntimeMode::Root),
                    AgentApproval::Phone
                );
                assert_eq!(
                    legacy.approval.managed(RuntimeMode::Shell),
                    AgentApproval::Client
                );
            }
            let split = IdentityPolicy {
                display_access: Some(DisplayAccess::View),
                ..legacy
            };
            assert!(!split.can_control() && !split.can_ack());
        }
        let mut blocked = IdentityPolicy {
            approval: AgentApproval::ReadOnly,
            display_access: Some(DisplayAccess::Control),
            ..Default::default()
        };
        assert!(blocked.validate().is_err());
        blocked.display_access = Some(DisplayAccess::Off);
        blocked.acknowledge = Some(true);
        assert!(blocked.validate().is_err());
    }

    #[test]
    fn proxy_config_ignores_obsolete_prompt_settings() {
        let legacy_toml = r#"
target_addr = "127.0.0.1:8765"
server_name = "cas.phone-mcp.internal"
server_cert_sha384 = "00"
ca_cert_path = "/tmp/ca.pem"
readonly_cert_path = "/tmp/ro.pem"
readonly_key_path = "/tmp/ro.key"
"#;
        let parsed: ProxyConfig = toml::from_str(legacy_toml).unwrap();
        let with_mode = format!("{legacy_toml}elicitation = \"local-biometric\"\n");
        let parsed2: ProxyConfig = toml::from_str(&with_mode).unwrap();
        assert_eq!(parsed, parsed2);

        let with_pass = format!("{legacy_toml}elicitation = \"passthrough\"\n");
        let parsed3: ProxyConfig = toml::from_str(&with_pass).unwrap();
        assert_eq!(parsed, parsed3);
    }
}
