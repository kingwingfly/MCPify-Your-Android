mod agents;
mod shell;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Parser, Subcommand};
use http::{HeaderValue, Method, Request, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_util::rt::{TokioExecutor, TokioIo};
use phone_mcp_core::{
    client_config::{ClientConfig, ClientFormat, StdioServer},
    config::{
        AllowedClients, DEFAULT_BRIDGE_PACKAGE, DEFAULT_CAPTURE_PACKAGE, DEFAULT_SERVER_NAME,
        DEFAULT_VDHOST_PACKAGE, ModePaths, ProxyConfig,
    },
    pqc::{
        ActRequestSigner, CaMetadata, HEADER_ACT_NONCE, HEADER_ACT_SIG, HEADER_ACT_TS,
        MlKem1024BackupCapsule, ServerCsr, build_act_transcript, build_client_tls_config,
        export_client_keying_material, format_sas, generate_act_nonce,
        generate_mlkem1024_backup_keypair, generate_root_ca, issue_client_cert, parse_sha384_hex,
        sha384, sha384_hex, unwrap_master_key_mlkem1024, verify_and_sign_server_csr,
        write_secret_file,
    },
    types::{ClientRole, HealthStatus, RuntimeMode},
};
use rustls::pki_types::ServerName;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use zeroize::Zeroizing;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[derive(Parser, Debug)]
#[command(
    name = "phone-mcp-ctl",
    about = "Offline ML-DSA-87 CA, USB ADB pairing, cert lifecycle & ML-KEM-1024 backup tool"
)]
struct Cli {
    /// Directory storing offline CA & local client PKI (default: ~/.config/phone-mcp/pki)
    #[arg(long)]
    pki_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Generate offline ML-DSA-87 Root CA and ML-KEM-1024 backup keypair on the host
    InitCa {
        #[arg(long, default_value = "Phone-MCP Offline ML-DSA-87 Root CA")]
        cn: String,
        #[arg(long, default_value_t = 1825)]
        validity_days: u32,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Pair the host with the phone over ADB: run `phone-mcpd init-csr` on device, sign ML-DSA-87 certs, push PKI
    Pair {
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long, default_value = DEFAULT_SERVER_NAME)]
        server_name: String,
        #[arg(long, default_value_t = 8765)]
        listen_port: u16,
        #[arg(long, default_value_t = 180)]
        server_days: u32,
        #[arg(long, default_value_t = 90)]
        readonly_days: u32,
        #[arg(long, default_value_t = 30)]
        act_days: u32,
        /// Optional override for phone daemon data directory
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Optional override for phone-mcpd binary path on device
        #[arg(long)]
        bin_path: Option<String>,
    },
    /// Enroll or remove individual users and devices without re-pairing the phone
    Agent {
        #[command(subcommand)]
        operation: agents::Operation,
    },
    /// Pair the three non-root apps on the device. Copy the Manager code on the phone first.
    ShellPair {
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Explicitly import just this peer, replacing its existing key if present.
        #[arg(long)]
        peer: Option<phone_mcp_core::types::PeerRole>,
    },
    /// Revoke a client certificate by SHA-384 fingerprint (or prefix) and sync allowlist
    Revoke {
        sha384: String,
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = true)]
        push: bool,
    },
    /// Rotate client ML-DSA-87 certificates (zero-downtime append or --prune-old)
    Rotate {
        /// Role to rotate: readonly, act, or all
        #[arg(long, default_value = "all")]
        role: String,
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long, default_value_t = 90)]
        readonly_days: u32,
        #[arg(long, default_value_t = 30)]
        act_days: u32,
        #[arg(long, default_value_t = false)]
        prune_old: bool,
        #[arg(long, default_value_t = true)]
        push: bool,
    },
    /// Export ML-KEM-1024 encrypted backup of phone's SQLite master.key (or --verify an existing capsule)
    BackupMasterKey {
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        bin_path: Option<String>,
        #[arg(long)]
        output: Option<PathBuf>,
        /// Verify an existing capsule locally by decapsulating with the host's ML-KEM-1024 secret key
        #[arg(long)]
        verify: Option<PathBuf>,
    },
    /// Show local PKI inventory, allowlist, and live phone daemon health.json via ADB
    Status {
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
    },
    /// Print direct stdio configuration for both phone-readonly and phone-act
    PrintMcpConfig {
        #[arg(long, visible_alias = "format", default_value = "json", help = ClientFormat::HELP)]
        client: ClientFormat,
        /// Path to phone-mcp-proxy binary (defaults to sibling of phone-mcp-ctl or "phone-mcp-proxy")
        #[arg(long)]
        proxy_bin: Option<PathBuf>,
        /// Path to proxy.toml (defaults to ~/.config/phone-mcp/proxy.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Include --auto-adb-forward in generated args
        #[arg(
            long, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true,
            default_value_t = true, default_missing_value = "true"
        )]
        auto_adb_forward: bool,
    },
    /// Emergency pause: send ML-DSA-87 signed `POST /internal/vd/pause` (destroys all VDs & blocks `/mcp/act`)
    Pause {
        /// Path to proxy.toml (defaults to ~/.config/phone-mcp/proxy.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Automatically run `adb forward tcp:<port> tcp:<port>` before dialing
        #[arg(
            long, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true,
            default_value_t = true, default_missing_value = "true"
        )]
        auto_adb_forward: bool,
        /// Optional ADB serial override
        #[arg(long)]
        serial: Option<String>,
    },
    /// Resume remote actuation: send ML-DSA-87 signed `POST /internal/vd/resume`
    Resume {
        /// Path to proxy.toml (defaults to ~/.config/phone-mcp/proxy.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Automatically run `adb forward tcp:<port> tcp:<port>` before dialing
        #[arg(
            long, action = clap::ArgAction::Set, num_args = 0..=1, require_equals = true,
            default_value_t = true, default_missing_value = "true"
        )]
        auto_adb_forward: bool,
        /// Optional ADB serial override
        #[arg(long)]
        serial: Option<String>,
    },
    /// Deploy phone-mcpd, shell_helper.dex (0444), Prism Display, Prism Capture and Prism Manager
    Deploy {
        #[arg(long, default_value = "root")]
        mode: RuntimeMode,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        data_dir: Option<PathBuf>,
        /// Repository root used to resolve default build artifacts
        #[arg(long)]
        repo_dir: Option<PathBuf>,
        /// Path to static aarch64-unknown-linux-musl phone-mcpd binary
        #[arg(long)]
        daemon_bin: Option<PathBuf>,
        /// Path to standalone read-only shell_helper.dex
        #[arg(long)]
        shell_helper_dex: Option<PathBuf>,
        /// Path to phone-vd-host-{root,noroot}.apk
        #[arg(long)]
        vdhost_apk: Option<PathBuf>,
        /// Path to phone-bridge-{root,noroot}.apk
        #[arg(long)]
        bridge_apk: Option<PathBuf>,
        /// Path to phone-capture-{root,noroot}.apk
        #[arg(long)]
        capture_apk: Option<PathBuf>,
        /// Skip installing Prism Capture, the notification and share adapter
        #[arg(long)]
        skip_capture: bool,
        /// Grant notification access to Prism Capture on this device
        #[arg(long, conflicts_with = "skip_capture")]
        enable_notifications: bool,
        /// Path to 90-phone-mcpd.sh boot script (root mode)
        #[arg(long)]
        boot_script: Option<PathBuf>,
        /// Skip installing Prism Manager
        #[arg(long, default_value_t = false)]
        skip_bridge: bool,
        /// Skip installing Prism Display (headless shell_helper.dex mode)
        #[arg(long, default_value_t = false)]
        skip_vdhost: bool,
        /// Do not restart phone-mcpd automatically after root deploy
        #[arg(long, default_value_t = false)]
        no_restart: bool,
        /// Explicitly switch the installed Prism apps between root and shell builds.
        #[arg(long)]
        replace_flavor: bool,
    },
}

fn default_config_root() -> Result<PathBuf> {
    let home = std::env::var("HOME").context("HOME environment variable not set")?;
    Ok(PathBuf::from(home).join(".config").join("phone-mcp"))
}

fn resolve_pki_dir(cli_dir: Option<PathBuf>) -> Result<PathBuf> {
    match cli_dir {
        Some(p) => Ok(p),
        None => Ok(default_config_root()?.join("pki")),
    }
}

fn sh_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

fn extract_json_object(raw: &str) -> Result<&str> {
    let start = raw.find('{').ok_or_else(|| {
        anyhow::anyhow!("output did not contain a JSON object starting with '{{'")
    })?;
    let end = raw
        .rfind('}')
        .ok_or_else(|| anyhow::anyhow!("output did not contain a JSON object ending with '}}'"))?;
    if end < start {
        bail!("malformed JSON object boundaries in output");
    }
    Ok(&raw[start..=end])
}

fn root_install_script(parent: &str, staged: &str, remote_dest: &str, chmod_octal: &str) -> String {
    let p = sh_single_quote(parent);
    let s = sh_single_quote(staged);
    let d = sh_single_quote(remote_dest);
    let m = sh_single_quote(chmod_octal);
    let tighten_parent =
        parent == "/data/adb/phone_mcpd" || parent.starts_with("/data/adb/phone_mcpd/");
    if tighten_parent {
        format!("mkdir -p {p} && chmod 700 {p} && mv {s} {d} && chown 0:0 {d} && chmod {m} {d}")
    } else {
        format!("mkdir -p {p} && mv {s} {d} && chown 0:0 {d} && chmod {m} {d}")
    }
}

struct Adb<'a> {
    serial: Option<&'a str>,
}

impl<'a> Adb<'a> {
    fn base(&self) -> Command {
        let mut cmd = Command::new("adb");
        if let Some(s) = self.serial {
            cmd.arg("-s").arg(s);
        }
        cmd
    }

    fn shell_capture(&self, args: &[&str]) -> Result<String> {
        let mut cmd = self.base();
        cmd.arg("shell");
        for a in args {
            cmd.arg(a);
        }
        let out = cmd.output().context("failed to execute adb shell")?;
        if !out.status.success() {
            bail!(
                "adb shell {:?} failed (rc={:?}): {}",
                args,
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Runs `script` atomically under `su -c '...'` on Android.
    /// Single-quoting the payload prevents remote `/system/bin/sh` from splitting `&&`/`;` onto uid=2000.
    fn shell_root(&self, script: &str) -> Result<String> {
        let remote_cmd = format!("su -c {}", sh_single_quote(script));
        self.shell_capture(&[&remote_cmd])
    }

    fn push(&self, local: &Path, remote: &str) -> Result<()> {
        let out = self
            .base()
            .arg("push")
            .arg(local)
            .arg(remote)
            .output()
            .context("failed to execute adb push")?;
        if !out.status.success() {
            bail!(
                "adb push {} -> {} failed: {}",
                local.display(),
                remote,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn install_apk(&self, apk: &Path) -> Result<()> {
        let out = self
            .base()
            .arg("install")
            .arg("-r")
            .arg(apk)
            .output()
            .with_context(|| format!("failed to execute adb install -r {}", apk.display()))?;
        if !out.status.success() {
            bail!(
                "adb install -r {} failed: {} {}",
                apk.display(),
                String::from_utf8_lossy(&out.stdout).trim(),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn configure_battery_exemption(&self, package: &str) {
        // Some Android shells report success even when the setting did not change.
        let apply =
            self.shell_capture(&["dumpsys", "deviceidle", "whitelist", &format!("+{package}")]);
        let check = self.shell_capture(&["cmd", "deviceidle", "whitelist", &format!("={package}")]);
        if check.as_deref().is_ok_and(|value| value.trim() == "true") {
            println!("  Verified battery optimization exemption for {package}");
        } else {
            eprintln!(
                "[warn] Could not verify the battery exemption for {package}. Check Unrestricted battery usage in Android app settings."
            );
            if let Err(error) = apply {
                eprintln!("[warn] {error}");
            }
        }
    }

    fn forward_tcp(&self, port: u16) -> Result<()> {
        let spec = format!("tcp:{port}");
        let out = self
            .base()
            .arg("forward")
            .arg(&spec)
            .arg(&spec)
            .output()
            .context("failed to execute adb forward")?;
        if !out.status.success() {
            bail!(
                "adb forward {spec} {spec} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn install_device_file(
        &self,
        mode: RuntimeMode,
        local: &Path,
        remote_dest: &str,
        chmod_octal: &str,
    ) -> Result<()> {
        match mode {
            RuntimeMode::Shell => {
                let parent = Path::new(remote_dest)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("/data/local/tmp/phone_mcpd/pki");
                self.shell_capture(&[&format!("mkdir -p {}", sh_single_quote(parent))])?;
                self.push(local, remote_dest)?;
                self.shell_capture(&[&format!(
                    "chmod {chmod_octal} {}",
                    sh_single_quote(remote_dest)
                )])?;
            }
            RuntimeMode::Root => {
                let fname = local
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("staged.tmp");
                let staged = format!("/data/local/tmp/.pmcp_stage_{fname}");
                self.push(local, &staged)?;
                let parent = Path::new(remote_dest)
                    .parent()
                    .and_then(|p| p.to_str())
                    .unwrap_or("/data/adb/phone_mcpd/pki");
                let script = root_install_script(parent, &staged, remote_dest, chmod_octal);
                let res = self.shell_root(&script);
                if res.is_err() {
                    let _ = self.shell_capture(&["rm", "-f", &staged]);
                }
                res?;
            }
        }
        Ok(())
    }
}

fn load_ca(pki_dir: &Path) -> Result<(String, Zeroizing<String>, CaMetadata)> {
    let ca_cert = std::fs::read_to_string(pki_dir.join("ca-cert.pem")).with_context(|| {
        format!(
            "CA not initialized in {} (run `phone-mcp-ctl init-ca`)",
            pki_dir.display()
        )
    })?;
    let ca_key = Zeroizing::new(
        std::fs::read_to_string(pki_dir.join("ca.key"))
            .with_context(|| format!("missing ca.key in {}", pki_dir.display()))?,
    );
    let meta_raw = std::fs::read_to_string(pki_dir.join("ca-meta.json"))
        .with_context(|| format!("missing ca-meta.json in {}", pki_dir.display()))?;
    let meta: CaMetadata = serde_json::from_str(&meta_raw)?;
    Ok((ca_cert, ca_key, meta))
}

fn cmd_init_ca(pki_dir: &Path, cn: &str, validity_days: u32, force: bool) -> Result<()> {
    let ca_key_path = pki_dir.join("ca.key");
    if ca_key_path.exists() && !force {
        bail!(
            "CA already exists at {} (pass --force to overwrite)",
            ca_key_path.display()
        );
    }
    let bundle = generate_root_ca(cn, validity_days)?;
    write_secret_file(&pki_dir.join("ca-cert.pem"), bundle.ca_cert_pem.as_bytes())?;
    write_secret_file(&ca_key_path, bundle.ca_key_pem.as_bytes())?;
    write_secret_file(
        &pki_dir.join("ca-meta.json"),
        serde_json::to_string_pretty(&bundle.ca_meta)?.as_bytes(),
    )?;

    let kem = generate_mlkem1024_backup_keypair()?;
    write_secret_file(
        &pki_dir.join("backup-mlkem1024.pub"),
        kem.public_key_b64.as_bytes(),
    )?;
    write_secret_file(
        &pki_dir.join("backup-mlkem1024.key"),
        kem.secret_key_b64.as_bytes(),
    )?;

    let fp = parse_sha384_hex(&bundle.ca_cert_sha384)?;
    println!(
        "[OK] Offline ML-DSA-87 Root CA initialized in {}",
        pki_dir.display()
    );
    println!("     CA SHA-384 : {}", bundle.ca_cert_sha384);
    println!("     CA SAS     : {}", format_sas(&fp));
    println!("     ML-KEM-1024 backup keypair saved (backup-mlkem1024.pub / .key 0600)");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_pair(
    pki_dir: &Path,
    mode: RuntimeMode,
    serial: Option<&str>,
    server_name: &str,
    listen_port: u16,
    server_days: u32,
    readonly_days: u32,
    act_days: u32,
    data_dir: Option<&Path>,
    bin_path: Option<&str>,
) -> Result<()> {
    let (_ca_cert_pem, ca_key_pem, ca_meta) = load_ca(pki_dir)?;
    let adb = Adb { serial };
    let paths = ModePaths::for_mode(mode, data_dir);
    let remote_bin = bin_path.map(str::to_string).unwrap_or_else(|| {
        paths
            .bin_dir
            .join("phone-mcpd")
            .to_string_lossy()
            .into_owned()
    });
    let remote_data = paths.data_dir.to_string_lossy().into_owned();

    // Prevent an accidental second pairing from replacing the running server's identity.
    let cert = sh_single_quote(&paths.server_cert_path.to_string_lossy());
    let check = format!("if test -e {cert}; then echo paired; else echo new; fi");
    let status = match mode {
        RuntimeMode::Root => adb.shell_root(&check)?,
        RuntimeMode::Shell => adb.shell_capture(&[&check])?,
    };
    if status.trim() != "new" {
        bail!("phone already paired, use agent request / approve / install to add a client");
    }

    // 1. Run `phone-mcpd init-csr` on device (server private key NEVER leaves cas!)
    println!("[1/4] Generating ML-DSA-87 server keypair & CSR on device ({mode})...");
    let csr_raw = match mode {
        RuntimeMode::Root => {
            let cmd = format!(
                "{bin} --mode root --data-dir {dir} init-csr --cn {cn}",
                bin = sh_single_quote(&remote_bin),
                dir = sh_single_quote(&remote_data),
                cn = sh_single_quote(server_name),
            );
            adb.shell_root(&cmd)?
        }
        RuntimeMode::Shell => adb.shell_capture(&[
            &remote_bin,
            "--mode",
            "shell",
            "--data-dir",
            &remote_data,
            "init-csr",
            "--cn",
            server_name,
        ])?,
    };
    let csr_json = extract_json_object(&csr_raw)
        .context("failed to locate ServerCsr JSON object in phone-mcpd init-csr output")?;
    let csr: ServerCsr = serde_json::from_str(csr_json)
        .context("failed to parse ServerCsr JSON from phone-mcpd init-csr")?;

    // 2. Verify ML-DSA-87 PoP & sign server certificate + issue role-scoped client certs
    println!("[2/4] Verifying ML-DSA-87 CSR PoP & signing RFC 9881 certificates...");
    let (srv_cert_pem, srv_fp_hex) =
        verify_and_sign_server_csr(&csr, &ca_key_pem, &ca_meta, server_days)?;
    write_secret_file(&pki_dir.join("server-cert.pem"), srv_cert_pem.as_bytes())?;

    let (ro_cert_pem, ro_key_pem, ro_fp_hex) = issue_client_cert(
        "client-readonly",
        ClientRole::Readonly,
        &ca_key_pem,
        &ca_meta,
        readonly_days,
    )?;
    let (act_cert_pem, act_key_pem, act_fp_hex) = issue_client_cert(
        "client-act",
        ClientRole::Act,
        &ca_key_pem,
        &ca_meta,
        act_days,
    )?;

    let ro_cert_path = pki_dir.join("client-readonly-cert.pem");
    let ro_key_path = pki_dir.join("client-readonly.key");
    let act_cert_path = pki_dir.join("client-act-cert.pem");
    let act_key_path = pki_dir.join("client-act.key");
    write_secret_file(&ro_cert_path, ro_cert_pem.as_bytes())?;
    write_secret_file(&ro_key_path, ro_key_pem.as_bytes())?;
    write_secret_file(&act_cert_path, act_cert_pem.as_bytes())?;
    write_secret_file(&act_key_path, act_key_pem.as_bytes())?;

    let allowlist_path = pki_dir.join("allowed_clients.toml");
    let mut allowlist = if allowlist_path.exists() {
        AllowedClients::load(&allowlist_path)?
    } else {
        AllowedClients::default()
    };
    allowlist.add_or_update("client-readonly", &ro_fp_hex, ClientRole::Readonly);
    allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);
    allowlist.save(&allowlist_path)?;

    // 3. Push ONLY ca-cert.pem, server-cert.pem, allowed_clients.toml to device
    println!("[3/4] Pushing public CA cert, signed server cert & allowlist to device...");
    adb.install_device_file(
        mode,
        &pki_dir.join("ca-cert.pem"),
        &paths.ca_cert_path.to_string_lossy(),
        "600",
    )?;
    adb.install_device_file(
        mode,
        &pki_dir.join("server-cert.pem"),
        &paths.server_cert_path.to_string_lossy(),
        "600",
    )?;
    adb.install_device_file(
        mode,
        &allowlist_path,
        &paths.allowed_clients_path.to_string_lossy(),
        "600",
    )?;

    // 4. Write Host proxy.toml
    let proxy_cfg_path = pki_dir.parent().unwrap_or(pki_dir).join("proxy.toml");
    let proxy_cfg = ProxyConfig {
        target_addr: format!("127.0.0.1:{listen_port}"),
        server_name: server_name.to_string(),
        server_cert_sha384: srv_fp_hex.clone(),
        ca_cert_path: pki_dir.join("ca-cert.pem"),
        readonly_cert_path: ro_cert_path,
        readonly_key_path: ro_key_path,
        act_cert_path: Some(act_cert_path),
        act_key_path: Some(act_key_path),
        adb_serial: serial.map(str::to_string),
        adb_port: listen_port,
        elicitation: None,
    };
    proxy_cfg.save(&proxy_cfg_path)?;

    let srv_fp = parse_sha384_hex(&srv_fp_hex)?;
    println!("[4/4] Pairing complete!");
    println!("     Server Cert SAS    : {}", format_sas(&srv_fp));
    println!("     Server SHA-384     : {srv_fp_hex}");
    println!("     Readonly SHA-384   : {ro_fp_hex}");
    println!("     Act SHA-384        : {act_fp_hex}");
    println!("     Host proxy.toml     : {}", proxy_cfg_path.display());
    println!(
        "     Run MCP stdio      : phone-mcp-proxy stdio --endpoint readonly --config {} --auto-adb-forward",
        proxy_cfg_path.display()
    );
    Ok(())
}

// Legacy CA tools must never publish a desktop copy of the allowlist over
// a phone-managed policy, or discard agents registered from another machine.
fn require_legacy_policy(
    pki: &Path,
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<()> {
    let paths = ModePaths::for_mode(mode, data_dir);
    let adb = Adb { serial };
    let cmd = format!(
        "test ! -e {} && cat {}",
        sh_single_quote(&paths.pki_dir.join("authority.json").to_string_lossy()),
        sh_single_quote(&paths.allowed_clients_path.to_string_lossy()),
    );
    let result = match mode {
        RuntimeMode::Root => adb.shell_root(&cmd),
        RuntimeMode::Shell => adb.shell_capture(&[&cmd]),
    }
    .context("expected a legacy phone pairing, use agent revoke for a phone-managed CA")?;
    let remote: AllowedClients = toml::from_str(result.trim())?;
    if remote != AllowedClients::load(&pki.join("allowed_clients.toml"))? {
        bail!("phone authorization list differs from local copy, refusing to overwrite");
    }
    Ok(())
}

fn cmd_revoke(
    pki_dir: &Path,
    sha384: &str,
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
    push: bool,
) -> Result<()> {
    if push {
        require_legacy_policy(pki_dir, mode, serial, data_dir)?;
    }
    let allowlist_path = pki_dir.join("allowed_clients.toml");
    let mut allowlist = AllowedClients::load(&allowlist_path)?;
    let prefix = sha384.trim().to_ascii_lowercase();
    if prefix.len() < 12 || !prefix.bytes().all(|c| c.is_ascii_hexdigit()) {
        bail!("use at least 12 SHA-384 hex digits");
    }
    if allowlist
        .clients
        .iter()
        .filter(|c| c.sha384.starts_with(&prefix))
        .count()
        > 1
    {
        bail!("ambiguous SHA-384 prefix, specify more digits");
    }
    let removed = allowlist.revoke(&prefix);
    if removed == 0 {
        bail!("no client entry matched SHA-384 prefix '{sha384}'");
    }
    allowlist.save(&allowlist_path)?;
    println!("[OK] Revoked {removed} client entry matching '{sha384}'");
    if push {
        let paths = ModePaths::for_mode(mode, data_dir);
        let adb = Adb { serial };
        adb.install_device_file(
            mode,
            &allowlist_path,
            &paths.allowed_clients_path.to_string_lossy(),
            "600",
        )?;
        println!("[OK] Synced updated allowed_clients.toml to device ({mode})");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn cmd_rotate(
    pki_dir: &Path,
    role: &str,
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
    readonly_days: u32,
    act_days: u32,
    prune_old: bool,
    push: bool,
) -> Result<()> {
    let (_ca_cert_pem, ca_key_pem, ca_meta) = load_ca(pki_dir)?;
    if push {
        require_legacy_policy(pki_dir, mode, serial, data_dir)?;
    }
    let allowlist_path = pki_dir.join("allowed_clients.toml");
    let mut allowlist = if allowlist_path.exists() {
        AllowedClients::load(&allowlist_path)?
    } else {
        AllowedClients::default()
    };

    let roles: Vec<(ClientRole, u32, &str, &str)> = match role.to_ascii_lowercase().as_str() {
        "readonly" => vec![(
            ClientRole::Readonly,
            readonly_days,
            "client-readonly-cert.pem",
            "client-readonly.key",
        )],
        "act" => vec![(
            ClientRole::Act,
            act_days,
            "client-act-cert.pem",
            "client-act.key",
        )],
        "all" => vec![
            (
                ClientRole::Readonly,
                readonly_days,
                "client-readonly-cert.pem",
                "client-readonly.key",
            ),
            (
                ClientRole::Act,
                act_days,
                "client-act-cert.pem",
                "client-act.key",
            ),
        ],
        other => bail!("invalid --role '{other}' (expected readonly, act, or all)"),
    };

    for (r, days, cert_file, key_file) in roles {
        let label = format!("client-{r}");
        if prune_old {
            allowlist
                .clients
                .retain(|c| c.role != r || c.label != label);
        }
        let (cert_pem, key_pem, fp_hex) =
            issue_client_cert(&label, r, &ca_key_pem, &ca_meta, days)?;
        write_secret_file(&pki_dir.join(cert_file), cert_pem.as_bytes())?;
        write_secret_file(&pki_dir.join(key_file), key_pem.as_bytes())?;
        allowlist.add_or_update(&label, &fp_hex, r);
        println!("[OK] Rotated {label} ({days}d): SHA-384={fp_hex}");
    }
    allowlist.save(&allowlist_path)?;

    if push {
        let paths = ModePaths::for_mode(mode, data_dir);
        let adb = Adb { serial };
        adb.install_device_file(
            mode,
            &allowlist_path,
            &paths.allowed_clients_path.to_string_lossy(),
            "600",
        )?;
        println!("[OK] Synced rotated allowed_clients.toml to device ({mode})");
    }
    Ok(())
}

fn cmd_backup_master_key(
    pki_dir: &Path,
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
    bin_path: Option<&str>,
    output: Option<&Path>,
    verify: Option<&Path>,
) -> Result<()> {
    if let Some(capsule_path) = verify {
        let sk_b64 = Zeroizing::new(
            std::fs::read_to_string(pki_dir.join("backup-mlkem1024.key"))
                .context("missing backup-mlkem1024.key in PKI dir")?,
        );
        let raw = std::fs::read_to_string(capsule_path)?;
        let capsule: MlKem1024BackupCapsule = serde_json::from_str(&raw)?;
        let _verified = unwrap_master_key_mlkem1024(&sk_b64, &capsule)?;
        println!(
            "[OK] Verified ML-KEM-1024 backup capsule {}",
            capsule_path.display()
        );
        return Ok(());
    }

    let pub_path = pki_dir.join("backup-mlkem1024.pub");
    if !pub_path.exists() {
        let kem = generate_mlkem1024_backup_keypair()?;
        write_secret_file(&pub_path, kem.public_key_b64.as_bytes())?;
        write_secret_file(
            &pki_dir.join("backup-mlkem1024.key"),
            kem.secret_key_b64.as_bytes(),
        )?;
    }

    let adb = Adb { serial };
    let paths = ModePaths::for_mode(mode, data_dir);
    let remote_bin = bin_path.map(str::to_string).unwrap_or_else(|| {
        paths
            .bin_dir
            .join("phone-mcpd")
            .to_string_lossy()
            .into_owned()
    });
    let remote_data = paths.data_dir.to_string_lossy().into_owned();
    let remote_pub = "/data/local/tmp/.pmcp_mlkem1024.pub";

    adb.push(&pub_path, remote_pub)?;
    let out = match mode {
        RuntimeMode::Root => {
            let cmd = format!(
                "{bin} --mode root --data-dir {dir} export-master-key-backup --recipient-mlkem1024-pub {pub_f}",
                bin = sh_single_quote(&remote_bin),
                dir = sh_single_quote(&remote_data),
                pub_f = sh_single_quote(remote_pub),
            );
            adb.shell_root(&cmd)
        }
        RuntimeMode::Shell => adb.shell_capture(&[
            &remote_bin,
            "--mode",
            "shell",
            "--data-dir",
            &remote_data,
            "export-master-key-backup",
            "--recipient-mlkem1024-pub",
            remote_pub,
        ]),
    };
    let _ = adb.shell_capture(&["rm", "-f", remote_pub]);
    let capsule_raw = out?;
    let capsule_json = extract_json_object(&capsule_raw)
        .context("failed to locate ML-KEM-1024 backup capsule JSON object in daemon output")?;
    let capsule: MlKem1024BackupCapsule =
        serde_json::from_str(capsule_json).context("invalid ML-KEM-1024 backup capsule JSON")?;

    let dest = output
        .map(PathBuf::from)
        .unwrap_or_else(|| pki_dir.join("master-key-backup.mlkem1024.json"));
    write_secret_file(&dest, serde_json::to_string_pretty(&capsule)?.as_bytes())?;
    println!(
        "[OK] Saved ML-KEM-1024 master-key backup capsule to {}",
        dest.display()
    );
    Ok(())
}

fn format_health_status_line(mode: RuntimeMode, h: &HealthStatus) -> String {
    let mut active_vds: Vec<&phone_mcp_core::types::VirtualDisplayInfo> =
        h.virtual_displays.iter().filter(|vd| vd.active).collect();
    if active_vds.is_empty()
        && let Some(vd) = h.virtual_display.as_ref().filter(|vd| vd.active)
    {
        active_vds.push(vd);
    }
    let vd_str = if active_vds.is_empty() {
        " vds=0".to_string()
    } else {
        let items: Vec<String> = active_vds
            .iter()
            .map(|vd| {
                let name = if vd.name.is_empty() {
                    "default"
                } else {
                    vd.name.as_str()
                };
                let label_suffix = vd
                    .app_label
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .map(|l| format!(",label={l}"))
                    .unwrap_or_default();
                let state_suffix = if vd.human_locked {
                    ",LOCKED".to_string()
                } else if vd.human_yield_remaining_ms > 0 {
                    format!(",yield={}ms", vd.human_yield_remaining_ms)
                } else {
                    String::new()
                };
                format!(
                    "id={}({},{}x{}@{},pkg={}{}{})",
                    vd.display_id.unwrap_or(0),
                    name,
                    vd.width.unwrap_or(0),
                    vd.height.unwrap_or(0),
                    vd.dpi.unwrap_or(0),
                    vd.foreground_pkg.as_deref().unwrap_or("-"),
                    label_suffix,
                    state_suffix
                )
            })
            .collect();
        format!(" vds={} [{}]", active_vds.len(), items.join(", "))
    };
    format!(
        "Device ({mode}): UP daemon={} uid={} bridge_connected={} capture_connected={} listener_connected={} vdhost_connected={} events={} rules={} capture_paused={} act_paused={} lockscreen_vd={} vd_bubble={} pqc={}/{}{}",
        h.daemon_ver,
        h.uid,
        h.bridge_connected,
        h.capture_connected,
        h.listener_connected,
        h.vdhost_connected,
        h.event_count,
        h.rule_count,
        h.capture_paused,
        h.act_paused,
        h.allow_lockscreen_vd,
        h.vd_bubble_enabled,
        h.pqc_kex,
        h.pqc_sig,
        vd_str
    )
}

fn cmd_status(
    pki_dir: &Path,
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
) -> Result<()> {
    println!("=== phone-mcp-ctl status ===");
    println!("PKI dir: {}", pki_dir.display());
    // Agent profiles deliberately carry only the public CA certificate.
    // Showing trust information must never require the CA signing key.
    let ca_path = pki_dir.join("ca-cert.pem");
    if ca_path.try_exists()? {
        let certs = phone_mcp_core::pqc::load_certs_pem(&std::fs::read(ca_path)?)?;
        let ca = certs.first().context("empty trust certificate file")?;
        println!("CA SAS : {}", format_sas(&sha384(ca.as_ref())));
    } else {
        println!("CA     : No public certificate in this local profile");
    }

    let allowlist_path = pki_dir.join("allowed_clients.toml");
    if allowlist_path.exists() {
        let al = AllowedClients::load(&allowlist_path)?;
        println!("Clients ({}):", al.clients.len());
        for c in &al.clients {
            println!(
                "  - {:16} role={:8} sha384={}..",
                c.label,
                c.role,
                &c.sha384[..24.min(c.sha384.len())]
            );
        }
    }

    let paths = ModePaths::for_mode(mode, data_dir);
    let adb = Adb { serial };
    let health_path = paths.health_path.to_string_lossy().into_owned();
    let health_raw = match mode {
        RuntimeMode::Root => adb.shell_root(&format!("cat {}", sh_single_quote(&health_path))),
        RuntimeMode::Shell => {
            if !shell::diagnose(&adb, &paths)? {
                return Ok(());
            }
            adb.shell_capture(&[&format!("cat {}", sh_single_quote(&health_path))])
        }
    };
    match health_raw {
        Ok(raw) => match extract_json_object(&raw)
            .and_then(|j| Ok(serde_json::from_str::<HealthStatus>(j)?))
        {
            Ok(h) => {
                println!("{}", format_health_status_line(mode, &h));
            }
            Err(_) => println!("Device ({mode}): unrecognized health.json format"),
        },
        Err(e) => println!("Device ({mode}): health.json unavailable ({e})"),
    }
    Ok(())
}

fn build_mcp_config(proxy_bin: &Path, proxy_config: &Path, auto_adb_forward: bool) -> ClientConfig {
    let bin = proxy_bin.to_string_lossy().into_owned();
    let cfg = proxy_config.to_string_lossy().into_owned();
    let make_args = |endpoint: &str| {
        let mut args = vec![
            "stdio".to_string(),
            "--endpoint".to_string(),
            endpoint.to_string(),
            "--config".to_string(),
            cfg.clone(),
        ];
        if auto_adb_forward {
            args.push("--auto-adb-forward".to_string());
        }
        args
    };
    ClientConfig {
        servers: ["readonly", "act"]
            .map(|role| {
                (
                    format!("phone-{role}"),
                    StdioServer {
                        command: bin.clone(),
                        args: make_args(role),
                    },
                )
            })
            .into(),
    }
}

fn resolve_proxy_config_path(pki_dir: &Path, config: Option<&Path>) -> PathBuf {
    match config {
        Some(p) => p.to_path_buf(),
        None => pki_dir.parent().unwrap_or(pki_dir).join("proxy.toml"),
    }
}

async fn send_signed_post_over_io<IO>(
    io: IO,
    tls_cfg: std::sync::Arc<rustls::ClientConfig>,
    server_name: &str,
    signer: &ActRequestSigner,
    path: &str,
    body: Bytes,
    before_send: impl FnOnce() -> Result<()>,
) -> Result<(http::StatusCode, String)>
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let sni = ServerName::try_from(server_name.to_string()).context("invalid server_name SNI")?;
    let tls = TlsConnector::from(tls_cfg)
        .connect(sni, io)
        .await
        .context("CNSA 2.0 PQC mTLS handshake failed")?;

    let (_, conn) = tls.get_ref();
    let suite = conn
        .negotiated_cipher_suite()
        .ok_or_else(|| anyhow!("missing negotiated TLS cipher suite"))?
        .suite();
    let kx = conn
        .negotiated_key_exchange_group()
        .ok_or_else(|| anyhow!("missing negotiated TLS key exchange group"))?
        .name();
    if suite != rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        || kx != rustls::NamedGroup::secp384r1MLKEM1024
    {
        bail!("unexpected TLS parameters suite={suite:?} kx={kx:?}");
    }
    let alpn = conn
        .alpn_protocol()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_else(|| "http/1.1".to_string());
    let exporter_key = export_client_keying_material(conn)?;

    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let nonce = generate_act_nonce()?;
    let body_hash = sha384(&body);
    let transcript =
        build_act_transcript("POST", path, "", "", ts, &nonce, &exporter_key, &body_hash);
    let sig_b64 = signer.sign_transcript(&transcript)?;

    let mut req_builder = Request::builder()
        .method(Method::POST)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::ACCEPT, "application/json")
        .header(HEADER_ACT_TS, ts.to_string())
        .header(HEADER_ACT_NONCE, nonce)
        .header(HEADER_ACT_SIG, sig_b64);

    if alpn == "h2" {
        let uri_str = format!("https://{server_name}{path}");
        req_builder = req_builder.uri(Uri::try_from(uri_str).context("invalid h2 URI")?);
    } else {
        req_builder = req_builder
            .uri(Uri::try_from(path).context("invalid h1 URI")?)
            .header(
                http::header::HOST,
                HeaderValue::from_str(server_name).context("invalid Host header")?,
            );
    }
    let req = req_builder.body(Full::new(body))?;

    let tokio_io = TokioIo::new(tls);
    let resp = if alpn == "h2" {
        let (mut sender, driver) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), tokio_io)
                .await
                .context("HTTP/2 handshake failed")?;
        tokio::spawn(async move {
            let _ = driver.await;
        });
        sender.ready().await.context("h2 sender not ready")?;
        before_send()?;
        sender
            .send_request(req)
            .await
            .context("h2 request send failed")?
    } else {
        let (mut sender, driver) = hyper::client::conn::http1::handshake(tokio_io)
            .await
            .context("HTTP/1.1 handshake failed")?;
        tokio::spawn(async move {
            let _ = driver.await;
        });
        sender.ready().await.context("h1 sender not ready")?;
        before_send()?;
        sender
            .send_request(req)
            .await
            .context("h1 request send failed")?
    };

    let status = resp.status();
    let resp_bytes = resp
        .into_body()
        .collect()
        .await
        .context("failed to read response body")?
        .to_bytes();
    Ok((status, String::from_utf8_lossy(&resp_bytes).into_owned()))
}

fn cmd_vd_pause_or_resume(
    pki_dir: &Path,
    config: Option<&Path>,
    auto_adb_forward: bool,
    serial: Option<&str>,
    pause: bool,
) -> Result<()> {
    let cfg_path = resolve_proxy_config_path(pki_dir, config);
    let cfg = ProxyConfig::load(&cfg_path)?;
    if auto_adb_forward {
        let effective_serial = serial.or(cfg.adb_serial.as_deref());
        let adb = Adb {
            serial: effective_serial,
        };
        if let Err(e) = adb.forward_tcp(cfg.adb_port) {
            eprintln!("[warn] adb forward skipped: {e}");
        }
    }

    let ca_pem = std::fs::read(&cfg.ca_cert_path)
        .with_context(|| format!("failed to read CA cert {}", cfg.ca_cert_path.display()))?;
    let act_cert_path = cfg
        .act_cert_path
        .as_ref()
        .ok_or_else(|| anyhow!("act_cert_path missing in {}", cfg_path.display()))?;
    let act_key_path = cfg
        .act_key_path
        .as_ref()
        .ok_or_else(|| anyhow!("act_key_path missing in {}", cfg_path.display()))?;
    let act_cert_pem = std::fs::read(act_cert_path)
        .with_context(|| format!("failed to read client-act cert {}", act_cert_path.display()))?;
    let act_key_pem =
        Zeroizing::new(std::fs::read(act_key_path).with_context(|| {
            format!("failed to read client-act key {}", act_key_path.display())
        })?);
    let act_key_str = std::str::from_utf8(&act_key_pem).context("client-act key is not UTF-8")?;
    let signer = ActRequestSigner::from_pem(act_key_str)?;
    let pin = parse_sha384_hex(&cfg.server_cert_sha384)?;
    let tls_cfg = build_client_tls_config(&ca_pem, &act_cert_pem, &act_key_pem, pin)?;

    let path = if pause {
        "/internal/vd/pause"
    } else {
        "/internal/vd/resume"
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to build Tokio runtime")?;
    let (status, body) = rt.block_on(async {
        let tcp = TcpStream::connect(&cfg.target_addr)
            .await
            .with_context(|| format!("failed to connect TCP to {}", cfg.target_addr))?;
        let _ = tcp.set_nodelay(true);
        send_signed_post_over_io(
            tcp,
            tls_cfg,
            &cfg.server_name,
            &signer,
            path,
            Bytes::from_static(b"{}"),
            || Ok(()),
        )
        .await
    })?;

    if !status.is_success() {
        bail!(
            "POST {path} rejected with HTTP {}: {}",
            status.as_u16(),
            body.trim()
        );
    }

    let action_label = if pause { "PAUSED" } else { "RESUMED" };
    println!(
        "[OK] Remote actuation {action_label} ({path}): {}",
        body.trim()
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DeployArtifacts {
    daemon_bin: PathBuf,
    shell_helper_dex: PathBuf,
    vdhost_apk: Option<PathBuf>,
    bridge_apk: Option<PathBuf>,
    capture_apk: Option<PathBuf>,
    boot_script: Option<PathBuf>,
}

fn discover_repo_dir(explicit: Option<&Path>) -> PathBuf {
    if let Some(p) = explicit {
        return p.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        if cwd.join("Cargo.toml").is_file() && cwd.join("crates").is_dir() {
            return cwd;
        }
        if cwd.join("phone-mcp/Cargo.toml").is_file() {
            return cwd.join("phone-mcp");
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        for anc in exe.ancestors() {
            if anc.join("Cargo.toml").is_file() && anc.join("crates").is_dir() {
                return anc.to_path_buf();
            }
        }
    }
    PathBuf::from(".")
}

#[allow(clippy::too_many_arguments)]
fn resolve_deploy_artifacts(
    mode: RuntimeMode,
    repo_dir: &Path,
    daemon_bin: Option<&Path>,
    shell_helper_dex: Option<&Path>,
    vdhost_apk: Option<&Path>,
    bridge_apk: Option<&Path>,
    capture_apk: Option<&Path>,
    skip_capture: bool,
    boot_script: Option<&Path>,
    skip_bridge: bool,
    skip_vdhost: bool,
) -> DeployArtifacts {
    let flavor = match mode {
        RuntimeMode::Root => "root",
        RuntimeMode::Shell => "noroot",
    };
    DeployArtifacts {
        daemon_bin: daemon_bin.map(PathBuf::from).unwrap_or_else(|| {
            repo_dir.join("target/aarch64-unknown-linux-musl/release/phone-mcpd")
        }),
        shell_helper_dex: shell_helper_dex
            .map(PathBuf::from)
            .unwrap_or_else(|| repo_dir.join("phone-vd-host/dist/shell_helper.dex")),
        vdhost_apk: if skip_vdhost {
            None
        } else {
            Some(vdhost_apk.map(PathBuf::from).unwrap_or_else(|| {
                repo_dir.join(format!("phone-vd-host/dist/phone-vd-host-{flavor}.apk"))
            }))
        },
        capture_apk: (!skip_capture).then(|| {
            capture_apk.map(PathBuf::from).unwrap_or_else(|| {
                repo_dir.join(format!("phone-capture/dist/phone-capture-{flavor}.apk"))
            })
        }),
        bridge_apk: if skip_bridge {
            None
        } else {
            Some(bridge_apk.map(PathBuf::from).unwrap_or_else(|| {
                repo_dir.join(format!("phone-bridge/dist/phone-bridge-{flavor}.apk"))
            }))
        },
        boot_script: if mode == RuntimeMode::Root {
            let candidate = boot_script
                .map(PathBuf::from)
                .unwrap_or_else(|| repo_dir.join("scripts/90-phone-mcpd.sh"));
            Some(candidate)
        } else {
            None
        },
    }
}

#[allow(clippy::too_many_arguments)]
fn cmd_deploy(
    mode: RuntimeMode,
    serial: Option<&str>,
    data_dir: Option<&Path>,
    repo_dir: Option<&Path>,
    daemon_bin: Option<&Path>,
    shell_helper_dex: Option<&Path>,
    vdhost_apk: Option<&Path>,
    bridge_apk: Option<&Path>,
    capture_apk: Option<&Path>,
    skip_capture: bool,
    boot_script: Option<&Path>,
    skip_bridge: bool,
    skip_vdhost: bool,
    enable_notifications: bool,
    no_restart: bool,
    replace_flavor: bool,
) -> Result<()> {
    let repo = discover_repo_dir(repo_dir);
    let artifacts = resolve_deploy_artifacts(
        mode,
        &repo,
        daemon_bin,
        shell_helper_dex,
        vdhost_apk,
        bridge_apk,
        capture_apk,
        skip_capture,
        boot_script,
        skip_bridge,
        skip_vdhost,
    );

    if !artifacts.daemon_bin.is_file() {
        bail!(
            "missing phone-mcpd binary at {} (build first with ./scripts/build-android.sh)",
            artifacts.daemon_bin.display()
        );
    }
    if !artifacts.shell_helper_dex.is_file() {
        bail!(
            "missing shell_helper.dex at {} (build first with python3 phone-vd-host/build.py)",
            artifacts.shell_helper_dex.display()
        );
    }
    if let Some(ref apk) = artifacts.vdhost_apk
        && !apk.is_file()
    {
        bail!(
            "missing phone-vd-host APK at {} (build first with python3 phone-vd-host/build.py or pass --skip-vdhost)",
            apk.display()
        );
    }
    if let Some(apk) = &artifacts.capture_apk
        && !apk.is_file()
    {
        bail!(
            "missing {} (run python3 phone-bridge/build.py or use --skip-capture)",
            apk.display()
        );
    }
    if let Some(ref apk) = artifacts.bridge_apk
        && !apk.is_file()
    {
        bail!(
            "missing phone-bridge APK at {} (build first with python3 phone-bridge/build.py or pass --skip-bridge)",
            apk.display()
        );
    }

    let adb = Adb { serial };
    let paths = ModePaths::for_mode(mode, data_dir);

    println!("=== phone-mcp-ctl deploy ({mode}) ===");
    if mode == RuntimeMode::Shell {
        shell::require_shell(&adb)?;
    }
    if !replace_flavor {
        // Check every selected package before installing even the first APK.
        for (pkg, selected) in [
            (DEFAULT_BRIDGE_PACKAGE, artifacts.bridge_apk.is_some()),
            (DEFAULT_CAPTURE_PACKAGE, artifacts.capture_apk.is_some()),
            (DEFAULT_VDHOST_PACKAGE, artifacts.vdhost_apk.is_some()),
        ] {
            if selected {
                shell::check_flavor(&adb, pkg, mode)?;
            }
        }
    }

    if let Some(ref apk) = artifacts.vdhost_apk {
        println!(
            "[1/4] Installing Prism Display ({DEFAULT_VDHOST_PACKAGE}) from {}...",
            apk.display()
        );
        adb.install_apk(apk)?;
        let _ = adb.shell_capture(&[
            "pm",
            "grant",
            DEFAULT_VDHOST_PACKAGE,
            "android.permission.POST_NOTIFICATIONS",
        ]);
        let _ = adb.shell_capture(&[
            "cmd",
            "notification",
            "set_bubbles",
            DEFAULT_VDHOST_PACKAGE,
            "1",
        ]);
        adb.configure_battery_exemption(DEFAULT_VDHOST_PACKAGE);
    } else {
        println!("[1/4] Skipping Prism Display (--skip-vdhost; using shell_helper.dex)");
    }

    if let Some(ref apk) = artifacts.bridge_apk {
        println!(
            "[2/4] Installing Prism Manager ({DEFAULT_BRIDGE_PACKAGE}) from {}...",
            apk.display()
        );
        adb.install_apk(apk)?;
    } else {
        println!("[2/4] Skipping Prism Manager");
    }

    if let Some(apk) = &artifacts.capture_apk {
        println!(
            "Installing Prism Capture ({DEFAULT_CAPTURE_PACKAGE}) from {}...",
            apk.display()
        );
        adb.install_apk(apk)?;
        adb.configure_battery_exemption(DEFAULT_CAPTURE_PACKAGE);
    }

    let remote_bin = paths
        .bin_dir
        .join("phone-mcpd")
        .to_string_lossy()
        .into_owned();
    let remote_dex = paths.shell_helper_dex_path.to_string_lossy().into_owned();

    println!(
        "[3/4] Deploying phone-mcpd -> {remote_bin} & shell_helper.dex (0444) -> {remote_dex}..."
    );
    match mode {
        RuntimeMode::Root => {
            if !no_restart {
                let _ = adb.shell_root("pkill -x phone-mcpd || true");
            }
            let init_dirs = format!(
                "mkdir -p {d} {b} {p} {db} {t} {r} && chmod 700 {d} {b} {p} {db} {t} {r}",
                d = sh_single_quote(&paths.data_dir.to_string_lossy()),
                b = sh_single_quote(&paths.bin_dir.to_string_lossy()),
                p = sh_single_quote(&paths.pki_dir.to_string_lossy()),
                db = sh_single_quote(&paths.db_dir.to_string_lossy()),
                t = sh_single_quote(&paths.tmp_dir.to_string_lossy()),
                r = sh_single_quote(&paths.run_dir.to_string_lossy()),
            );
            adb.shell_root(&init_dirs)?;
            adb.install_device_file(mode, &artifacts.daemon_bin, &remote_bin, "700")?;
            adb.install_device_file(mode, &artifacts.shell_helper_dex, &remote_dex, "444")?;

            // Only the APKs selected for this deployment may establish initial trust.
            // An existing pin cannot be changed by deploy, even after an uninstall.
            for (role, apk) in [
                ("bridge", &artifacts.bridge_apk),
                ("capture", &artifacts.capture_apk),
                ("vdhost", &artifacts.vdhost_apk),
            ] {
                if let Some(apk) = apk {
                    let digest = sha384_hex(&std::fs::read(apk)?);
                    adb.shell_root(&format!(
                        "{} --mode root --data-dir {} peer-cert --peer {role} --apk-sha384 {digest}",
                        sh_single_quote(&remote_bin),
                        sh_single_quote(&paths.data_dir.to_string_lossy()),
                    )).with_context(|| format!("verify installed {role} signer with peer-cert"))?;
                }
            }

            if let Some(ref boot) = artifacts.boot_script
                && boot.is_file()
            {
                adb.install_device_file(mode, boot, "/data/adb/service.d/90-phone-mcpd.sh", "755")?;
            }

            if !no_restart {
                println!("[4/4] Starting phone-mcpd via /data/adb/service.d/90-phone-mcpd.sh...");
                adb.shell_root("/data/adb/service.d/90-phone-mcpd.sh")?;
            } else {
                println!("[4/4] Skipped daemon restart (--no-restart).");
            }
            println!(
                "[OK] Root deploy complete. Run `phone-mcp-ctl status --mode root` to verify."
            );
        }
        RuntimeMode::Shell => {
            for dir in [
                &paths.data_dir,
                &paths.bin_dir,
                &paths.pki_dir,
                &paths.db_dir,
                &paths.tmp_dir,
                &paths.run_dir,
            ] {
                let ds = dir.to_string_lossy().into_owned();
                let path = sh_single_quote(&ds);
                adb.shell_capture(&[&format!("mkdir -p {path} && chmod 700 {path}")])?;
            }
            adb.install_device_file(mode, &artifacts.daemon_bin, &remote_bin, "700")?;
            adb.install_device_file(mode, &artifacts.shell_helper_dex, &remote_dex, "444")?;

            println!("[4/4] Non-root shell deploy complete!");
            println!("Next steps for --mode shell (UID 2000 / ADB / Shizuku):");
            println!(
                "  1. On a new phone, initialize its local CA once: phone-mcp-ctl agent init --mode shell"
            );
            println!(
                "     Enroll a dedicated profile with phone-mcp-ctl --pki-dir PATH/pki agent enroll --mode shell --name NAME"
            );
            if !skip_bridge && !skip_capture && !skip_vdhost {
                println!(
                    "  2. Copy the pairing code in Prism Manager > Settings, then run phone-mcp-ctl shell-pair"
                );
            } else {
                println!(
                    "  2. Pair installed apps with phone-mcp-ctl shell-pair --peer bridge|capture|vdhost"
                );
            }
            println!(
                "  3. Start daemon via ADB or Shizuku launcher in Prism Manager:\n     adb shell {remote_bin} --mode shell serve"
            );
        }
    }

    if artifacts.capture_apk.is_some() {
        if enable_notifications {
            adb.shell_capture(&[
                "cmd",
                "notification",
                "allow_listener",
                &format!("{DEFAULT_CAPTURE_PACKAGE}/{DEFAULT_CAPTURE_PACKAGE}.CaptureService"),
                "0",
            ])?;
        } else {
            println!("Check notification access for Prism Capture (棱镜采集) in Android settings.");
        }
    }
    Ok(())
}

fn cmd_print_mcp_config(
    client: ClientFormat,
    pki_dir: &Path,
    proxy_bin: Option<&Path>,
    config: Option<&Path>,
    auto_adb_forward: bool,
) -> Result<()> {
    let resolved_bin = match proxy_bin {
        Some(p) => p.to_path_buf(),
        None => std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("phone-mcp-proxy")))
            .filter(|p| p.exists())
            .unwrap_or_else(|| PathBuf::from("phone-mcp-proxy")),
    };
    let resolved_cfg = resolve_proxy_config_path(pki_dir, config);
    let local = ProxyConfig::load(&resolved_cfg)
        .map(|c| c.target_addr.starts_with("127.0.0.1:"))
        .unwrap_or(true);
    let doc = build_mcp_config(&resolved_bin, &resolved_cfg, auto_adb_forward && local);
    println!("{}", doc.render(client)?.trim_end());
    Ok(())
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let pki_dir = resolve_pki_dir(cli.pki_dir)?;

    match cli.command {
        Commands::InitCa {
            cn,
            validity_days,
            force,
        } => cmd_init_ca(&pki_dir, &cn, validity_days, force),
        Commands::Pair {
            mode,
            serial,
            server_name,
            listen_port,
            server_days,
            readonly_days,
            act_days,
            data_dir,
            bin_path,
        } => cmd_pair(
            &pki_dir,
            mode,
            serial.as_deref(),
            &server_name,
            listen_port,
            server_days,
            readonly_days,
            act_days,
            data_dir.as_deref(),
            bin_path.as_deref(),
        ),
        Commands::Agent { operation } => agents::run(&pki_dir, operation),
        Commands::ShellPair {
            serial,
            data_dir,
            peer,
        } => shell::pair(
            &Adb {
                serial: serial.as_deref(),
            },
            &ModePaths::for_mode(RuntimeMode::Shell, data_dir.as_deref()),
            peer,
        ),
        Commands::Revoke {
            sha384,
            mode,
            serial,
            data_dir,
            push,
        } => cmd_revoke(
            &pki_dir,
            &sha384,
            mode,
            serial.as_deref(),
            data_dir.as_deref(),
            push,
        ),
        Commands::Rotate {
            role,
            mode,
            serial,
            data_dir,
            readonly_days,
            act_days,
            prune_old,
            push,
        } => cmd_rotate(
            &pki_dir,
            &role,
            mode,
            serial.as_deref(),
            data_dir.as_deref(),
            readonly_days,
            act_days,
            prune_old,
            push,
        ),
        Commands::BackupMasterKey {
            mode,
            serial,
            data_dir,
            bin_path,
            output,
            verify,
        } => cmd_backup_master_key(
            &pki_dir,
            mode,
            serial.as_deref(),
            data_dir.as_deref(),
            bin_path.as_deref(),
            output.as_deref(),
            verify.as_deref(),
        ),
        Commands::Status {
            mode,
            serial,
            data_dir,
        } => cmd_status(&pki_dir, mode, serial.as_deref(), data_dir.as_deref()),
        Commands::PrintMcpConfig {
            client,
            proxy_bin,
            config,
            auto_adb_forward,
        } => cmd_print_mcp_config(
            client,
            &pki_dir,
            proxy_bin.as_deref(),
            config.as_deref(),
            auto_adb_forward,
        ),
        Commands::Pause {
            config,
            auto_adb_forward,
            serial,
        } => cmd_vd_pause_or_resume(
            &pki_dir,
            config.as_deref(),
            auto_adb_forward,
            serial.as_deref(),
            true,
        ),
        Commands::Resume {
            config,
            auto_adb_forward,
            serial,
        } => cmd_vd_pause_or_resume(
            &pki_dir,
            config.as_deref(),
            auto_adb_forward,
            serial.as_deref(),
            false,
        ),
        Commands::Deploy {
            mode,
            serial,
            data_dir,
            repo_dir,
            daemon_bin,
            shell_helper_dex,
            vdhost_apk,
            bridge_apk,
            capture_apk,
            skip_capture,
            enable_notifications,
            boot_script,
            skip_bridge,
            skip_vdhost,
            no_restart,
            replace_flavor,
        } => cmd_deploy(
            mode,
            serial.as_deref(),
            data_dir.as_deref(),
            repo_dir.as_deref(),
            daemon_bin.as_deref(),
            shell_helper_dex.as_deref(),
            vdhost_apk.as_deref(),
            bridge_apk.as_deref(),
            capture_apk.as_deref(),
            skip_capture,
            boot_script.as_deref(),
            skip_bridge,
            skip_vdhost,
            enable_notifications,
            no_restart,
            replace_flavor,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::pqc::{
        generate_server_key_and_csr, random_bytes, wrap_master_key_mlkem1024,
    };

    #[test]
    fn adb_forwarding_can_be_disabled_for_existing_tunnels() {
        for command in ["pause", "resume", "print-mcp-config"] {
            for (flag, expected) in [
                (None, true),
                (Some("--auto-adb-forward"), true),
                (Some("--auto-adb-forward=false"), false),
            ] {
                let args = ["phone-mcp-ctl", command].into_iter().chain(flag);
                let enabled = match Cli::try_parse_from(args).unwrap().command {
                    Commands::Pause {
                        auto_adb_forward, ..
                    }
                    | Commands::Resume {
                        auto_adb_forward, ..
                    }
                    | Commands::PrintMcpConfig {
                        auto_adb_forward, ..
                    } => auto_adb_forward,
                    _ => unreachable!(),
                };
                assert_eq!(enabled, expected, "{command} {flag:?}");
            }
        }
    }

    #[test]
    fn offline_ca_csr_rotate_revoke_and_backup_verify() {
        let dir = std::env::temp_dir().join(format!("pmcp_ctl_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        cmd_init_ca(&dir, "Test CA", 365, true).unwrap();

        let (_ca_cert, ca_key, ca_meta) = load_ca(&dir).unwrap();
        let (_srv_key, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into()],
        )
        .unwrap();
        let (_srv_cert, srv_fp) = verify_and_sign_server_csr(&csr, &ca_key, &ca_meta, 180).unwrap();
        assert_eq!(srv_fp.len(), 96);

        cmd_rotate(
            &dir,
            "all",
            RuntimeMode::Root,
            None,
            None,
            90,
            30,
            false,
            false,
        )
        .unwrap();
        let al = AllowedClients::load(&dir.join("allowed_clients.toml")).unwrap();
        assert_eq!(al.clients.len(), 2);

        let ro_prefix = al.clients[0].sha384[..16].to_string();
        cmd_revoke(&dir, &ro_prefix, RuntimeMode::Root, None, None, false).unwrap();
        let al2 = AllowedClients::load(&dir.join("allowed_clients.toml")).unwrap();
        assert_eq!(al2.clients.len(), 1);

        // Verify ML-KEM-1024 capsule round-trip via cmd_backup_master_key --verify
        let pub_b64 = std::fs::read_to_string(dir.join("backup-mlkem1024.pub")).unwrap();
        let mk = random_bytes::<32>().unwrap();
        let capsule = wrap_master_key_mlkem1024(&pub_b64, &mk).unwrap();
        let cap_path = dir.join("test_capsule.json");
        std::fs::write(&cap_path, serde_json::to_string_pretty(&capsule).unwrap()).unwrap();
        cmd_backup_master_key(
            &dir,
            RuntimeMode::Root,
            None,
            None,
            None,
            None,
            Some(&cap_path),
        )
        .unwrap();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_multiline_pretty_json_with_noise_and_quotes_su_safely() {
        let noisy_pretty = "INFO booting\n{\n  \"version\": 1,\n  \"alg\": \"ML-DSA-87\",\n  \"cn\": \"cas.phone-mcp.internal\",\n  \"sans\": [\"cas.phone-mcp.internal\"],\n  \"public_key_b64\": \"AAAA\",\n  \"pop_sig_b64\": \"BBBB\"\n}\ntrailing notice\n";
        let extracted = extract_json_object(noisy_pretty).unwrap();
        let csr: ServerCsr = serde_json::from_str(extracted).unwrap();
        assert_eq!(csr.cn, "cas.phone-mcp.internal");
        assert_eq!(csr.alg, "ML-DSA-87");

        let quoted = sh_single_quote("mkdir -p '/data/adb/phone_mcpd' && id");
        assert_eq!(quoted, "'mkdir -p '\\''/data/adb/phone_mcpd'\\'' && id'");
        let su_cmd = format!("su -c {quoted}");
        assert!(su_cmd.starts_with("su -c '") && su_cmd.ends_with('\''));
    }

    #[test]
    fn generates_mcp_client_config_for_readonly_and_act() {
        let doc = build_mcp_config(
            Path::new("/usr/local/bin/phone-mcp-proxy"),
            Path::new("/Users/test/.config/phone-mcp/proxy.toml"),
            true,
        );
        let doc = serde_json::to_value(doc).unwrap();
        let ro = &doc["mcpServers"]["phone-readonly"];
        let act = &doc["mcpServers"]["phone-act"];
        assert_eq!(ro["command"], "/usr/local/bin/phone-mcp-proxy");
        assert_eq!(ro["args"][2], "readonly");
        assert_eq!(act["args"][2], "act");
        assert_eq!(act["args"][5], "--auto-adb-forward");
    }

    #[test]
    fn formats_multi_vd_and_vd_bubble_status_line() {
        let health = HealthStatus {
            daemon_ver: "0.1.0".into(),
            mode: RuntimeMode::Root,
            uid: 0,
            started_at_ms: 1,
            updated_at_ms: 2,
            bridge_connected: true,
            capture_connected: false,
            listener_connected: false,
            vdhost_connected: true,
            bridge_flavor: Some("root".into()),
            bridge_uid: Some(10225),
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
            event_count: 12,
            rule_count: 3,
            listen_addr: "127.0.0.1:8765".into(),
            pqc_kex: "SECP384R1MLKEM1024".into(),
            pqc_sig: "ML-DSA-87".into(),
            virtual_display: None,
            virtual_displays: vec![
                phone_mcp_core::types::VirtualDisplayInfo {
                    layout_id: None,
                    active: true,
                    name: "default".into(),
                    display_id: Some(6),
                    width: Some(1080),
                    height: Some(2340),
                    dpi: Some(440),
                    foreground_pkg: Some("com.android.settings".into()),
                    app_label: Some("设置".into()),
                    icon_sha256: Some("abc".into()),
                    idle_timeout_secs: 600,
                    allow_lockscreen_vd: false,
                    human_locked: false,
                    human_yield_remaining_ms: 3500,
                    app_exited: false,
                },
                phone_mcp_core::types::VirtualDisplayInfo {
                    layout_id: None,
                    active: true,
                    name: "reader".into(),
                    display_id: Some(7),
                    width: Some(1080),
                    height: Some(2340),
                    dpi: Some(440),
                    foreground_pkg: None,
                    app_label: None,
                    icon_sha256: None,
                    idle_timeout_secs: 600,
                    allow_lockscreen_vd: false,
                    human_locked: true,
                    human_yield_remaining_ms: 0,
                    app_exited: false,
                },
            ],
        };
        let line = format_health_status_line(RuntimeMode::Root, &health);
        assert!(line.contains("vdhost_connected=true"));
        assert!(line.contains("lockscreen_vd=false"));
        assert!(line.contains("vd_bubble=true"));
        assert!(line.contains(
            "id=6(default,1080x2340@440,pkg=com.android.settings,label=设置,yield=3500ms)"
        ));
        assert!(line.contains("id=7(reader,1080x2340@440,pkg=-,LOCKED)"));
    }

    #[test]
    fn resolves_deploy_artifacts_for_root_shell_and_skip_bridge() {
        let repo = Path::new("/opt/phone-mcp");
        let root_full = resolve_deploy_artifacts(
            RuntimeMode::Root,
            repo,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            false,
            false,
        );
        assert_eq!(
            root_full.vdhost_apk.unwrap(),
            PathBuf::from("/opt/phone-mcp/phone-vd-host/dist/phone-vd-host-root.apk")
        );
        assert_eq!(
            root_full.bridge_apk.unwrap(),
            PathBuf::from("/opt/phone-mcp/phone-bridge/dist/phone-bridge-root.apk")
        );
        assert!(root_full.boot_script.is_some());
        assert!(
            root_full
                .capture_apk
                .unwrap()
                .ends_with("phone-capture-root.apk")
        );

        let shell_core_only = resolve_deploy_artifacts(
            RuntimeMode::Shell,
            repo,
            None,
            None,
            None,
            None,
            None,
            false,
            None,
            true,
            false,
        );
        assert_eq!(
            shell_core_only.vdhost_apk.unwrap(),
            PathBuf::from("/opt/phone-mcp/phone-vd-host/dist/phone-vd-host-noroot.apk")
        );
        assert!(shell_core_only.bridge_apk.is_none());
        assert!(
            shell_core_only
                .capture_apk
                .unwrap()
                .ends_with("phone-capture-noroot.apk")
        );
        assert!(shell_core_only.boot_script.is_none());

        // Never chmod 700 /data/adb/service.d when deploying 90-phone-mcpd.sh; tighten only under /data/adb/phone_mcpd
        let svc_script = root_install_script(
            "/data/adb/service.d",
            "/data/local/tmp/.pmcp_stage_90-phone-mcpd.sh",
            "/data/adb/service.d/90-phone-mcpd.sh",
            "755",
        );
        assert!(!svc_script.contains("chmod 700"));
        assert!(svc_script.contains("chmod '755' '/data/adb/service.d/90-phone-mcpd.sh'"));

        let pki_script = root_install_script(
            "/data/adb/phone_mcpd/pki",
            "/data/local/tmp/.pmcp_stage_ca.pem",
            "/data/adb/phone_mcpd/pki/ca-cert.pem",
            "644",
        );
        assert!(pki_script.contains("chmod 700 '/data/adb/phone_mcpd/pki'"));
    }

    #[tokio::test]
    async fn pause_and_resume_sign_channel_bound_mldsa87_over_pqc_mtls_h2() {
        use hyper_util::server::conn::auto::Builder as AutoServerBuilder;
        use phone_mcp_core::pqc::{
            build_server_tls_config, extract_server_session_auth, verify_act_request,
        };
        use tokio_rustls::TlsAcceptor;

        let ca = generate_root_ca("Ctl Pause/Resume CA", 365).unwrap();
        let (srv_key, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into()],
        )
        .unwrap();
        let (srv_cert, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (act_cert, act_key, act_fp_hex) = issue_client_cert(
            "client-act",
            ClientRole::Act,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_or_update("client-act", &act_fp_hex, ClientRole::Act);

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert.as_bytes(),
            srv_key.as_bytes(),
        )
        .unwrap();
        let cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            act_cert.as_bytes(),
            act_key.as_bytes(),
            parse_sha384_hex(&srv_fp_hex).unwrap(),
        )
        .unwrap();
        let signer = ActRequestSigner::from_pem(&act_key).unwrap();

        for target_path in ["/internal/vd/pause", "/internal/vd/resume"] {
            let (s_io, c_io) = tokio::io::duplex(64 * 1024);
            let acc = TlsAcceptor::from(srv_cfg.clone());
            let al = allowlist.clone();
            let expected = target_path.to_string();
            let _srv = tokio::spawn(async move {
                let tls = acc.accept(s_io).await.unwrap();
                let auth =
                    std::sync::Arc::new(extract_server_session_auth(tls.get_ref().1, &al).unwrap());
                let svc = hyper::service::service_fn(move |req: Request<hyper::body::Incoming>| {
                    let auth = auth.clone();
                    let expected = expected.clone();
                    async move {
                        let path = req.uri().path().to_string();
                        let ts: i64 = req
                            .headers()
                            .get(HEADER_ACT_TS)
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let nonce = req
                            .headers()
                            .get(HEADER_ACT_NONCE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let sig = req
                            .headers()
                            .get(HEADER_ACT_SIG)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let body = req.into_body().collect().await.unwrap().to_bytes();
                        let transcript = build_act_transcript(
                            "POST",
                            &path,
                            "",
                            "",
                            ts,
                            &nonce,
                            &auth.exporter_key,
                            &sha384(&body),
                        );
                        if path == expected
                            && verify_act_request(&auth.client_cert_der, &transcript, &sig).is_ok()
                        {
                            Ok::<_, std::convert::Infallible>(
                                http::Response::builder()
                                    .status(http::StatusCode::OK)
                                    .body(Full::new(Bytes::from(format!(
                                        "{{\"ok\":true,\"path\":\"{path}\"}}"
                                    ))))
                                    .unwrap(),
                            )
                        } else {
                            Ok(http::Response::builder()
                                .status(http::StatusCode::UNAUTHORIZED)
                                .body(Full::new(Bytes::from_static(b"unauthorized")))
                                .unwrap())
                        }
                    }
                });
                let _ = AutoServerBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });

            let (status, body) = send_signed_post_over_io(
                c_io,
                cli_cfg.clone(),
                "cas.phone-mcp.internal",
                &signer,
                target_path,
                Bytes::from_static(b"{}"),
                || Ok(()),
            )
            .await
            .unwrap();
            assert_eq!(status, http::StatusCode::OK);
            assert!(body.contains(target_path));
        }
    }
}
