use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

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
    pub policy: AgentPolicy,
    /// Present for a delegated pair of readonly and Act certificates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_id: Option<String>,
    /// The original Act pin survives certificate renewal. It never authorizes TLS.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enrollment_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    pub label: String,
    pub sha384: String,
    pub role: ClientRole,
}

/// Older pairings keep the desktop approval path until the unlocked owner opts in.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentApproval {
    #[default]
    Desktop,
    Phone,
    AllowedApps,
    ReadOnly,
}

impl AgentApproval {
    pub fn uses_phone(self) -> bool {
        matches!(self, Self::Phone | Self::AllowedApps)
    }
}

/// Absent package list inherits the global gates. An explicit empty list allows no apps.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentPolicy {
    #[serde(default)]
    pub approval: AgentApproval,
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

impl AgentPolicy {
    pub fn validate(&self) -> Result<()> {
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
                    pkg.len() <= 255
                        && pkg.contains('.')
                        && pkg.split('.').all(|part| part
                            .as_bytes()
                            .first()
                            .is_some_and(u8::is_ascii_alphabetic)
                            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
                        && !crate::safety::is_hard_denied_package(pkg),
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
    pub fn scope(&self) -> Option<&str> {
        self.enrollment_id.as_deref().or(self.agent_id.as_deref())
    }

    pub fn is_current(&self) -> bool {
        self.expires_at
            .is_none_or(|end| time::OffsetDateTime::now_utc().unix_timestamp() < end)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllowedClients {
    #[serde(default)]
    pub clients: Vec<AllowedClientEntry>,
}

impl AllowedClients {
    pub fn load(path: &Path) -> Result<Self> {
        let raw = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read allowed_clients from {}", path.display()))?;
        let mut parsed: Self = toml::from_str(&raw)
            .with_context(|| format!("failed to parse TOML in {}", path.display()))?;
        let managed = path.with_file_name("authority.json").try_exists()?;
        let mut seen = std::collections::HashSet::new();
        let mut scopes = std::collections::HashSet::new();
        let mut labels = std::collections::HashSet::new();
        for c in &mut parsed.clients {
            c.sha384 = c.sha384.trim().to_ascii_lowercase();
            if managed {
                c.policy.validate()?;
                let id = c
                    .agent_id
                    .as_deref()
                    .context("missing agent scope in phone-managed PKI")?;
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
        }
        if managed {
            for c in &parsed.clients {
                let sibling = parsed
                    .clients
                    .iter()
                    .filter(|other| {
                        other.agent_id == c.agent_id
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
        }
        Ok(parsed)
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        let s = toml::to_string_pretty(self)?;
        write_secret_file(path, s.as_bytes())
    }

    pub fn find_by_sha384(&self, fp: &[u8; 48]) -> Option<&AllowedClientEntry> {
        let hex_fp = hex_encode(fp);
        self.clients
            .iter()
            .find(|c| c.is_current() && c.sha384.eq_ignore_ascii_case(&hex_fp))
    }

    pub fn add_or_update(
        &mut self,
        label: impl Into<String>,
        sha384: impl Into<String>,
        role: ClientRole,
    ) {
        let sha384 = sha384.into().trim().to_ascii_lowercase();
        let label = label.into();
        if let Some(existing) = self
            .clients
            .iter_mut()
            .find(|c| c.sha384.eq_ignore_ascii_case(&sha384))
        {
            existing.label = label;
            existing.role = role;
        } else {
            self.clients.push(AllowedClientEntry {
                policy: Default::default(),
                agent_id: None,
                enrollment_id: None,
                expires_at: None,
                label,
                sha384,
                role,
            });
        }
    }

    pub fn revoke(&mut self, sha384_or_prefix: &str) -> usize {
        let needle = sha384_or_prefix.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return 0;
        }
        let before = self.clients.len();
        self.clients
            .retain(|c| !c.sha384.to_ascii_lowercase().starts_with(&needle));
        before - self.clients.len()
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

/// Controls how `phone-mcp-proxy stdio` handles server-to-client MCP `elicitation/create` requests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ElicitationMode {
    /// Intercept `elicitation/create` locally in `phone-mcp-proxy` and require a fresh uncached
    /// macOS Touch ID / Apple Watch / login password confirmation (zero AppKit, fail-closed).
    LocalBiometric,
    /// Forward `elicitation/create` directly to the MCP host over stdio unmodified.
    Passthrough,
}

impl ElicitationMode {
    pub const fn platform_default() -> Self {
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            Self::LocalBiometric
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            Self::Passthrough
        }
    }
}

impl fmt::Display for ElicitationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LocalBiometric => f.write_str("local-biometric"),
            Self::Passthrough => f.write_str("passthrough"),
        }
    }
}

impl FromStr for ElicitationMode {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "local-biometric" | "local_biometric" => Ok(Self::LocalBiometric),
            "passthrough" => Ok(Self::Passthrough),
            other => anyhow::bail!(
                "invalid elicitation mode '{other}' (expected 'local-biometric' or 'passthrough')"
            ),
        }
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elicitation: Option<ElicitationMode>,
}

fn default_adb_port() -> u16 {
    8765
}

impl ProxyConfig {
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
    fn proxy_config_elicitation_field_is_optional_and_kebab_case() {
        let legacy_toml = r#"
target_addr = "127.0.0.1:8765"
server_name = "cas.phone-mcp.internal"
server_cert_sha384 = "00"
ca_cert_path = "/tmp/ca.pem"
readonly_cert_path = "/tmp/ro.pem"
readonly_key_path = "/tmp/ro.key"
"#;
        let parsed: ProxyConfig = toml::from_str(legacy_toml).unwrap();
        assert_eq!(parsed.elicitation, None);

        let with_mode = format!("{legacy_toml}elicitation = \"local-biometric\"\n");
        let parsed2: ProxyConfig = toml::from_str(&with_mode).unwrap();
        assert_eq!(parsed2.elicitation, Some(ElicitationMode::LocalBiometric));

        let with_pass = format!("{legacy_toml}elicitation = \"passthrough\"\n");
        let parsed3: ProxyConfig = toml::from_str(&with_pass).unwrap();
        assert_eq!(parsed3.elicitation, Some(ElicitationMode::Passthrough));
    }
}
