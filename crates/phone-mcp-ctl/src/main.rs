use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use phone_mcp_core::{
    config::{AllowedClients, DEFAULT_SERVER_NAME, ModePaths, ProxyConfig},
    pqc::{
        CaMetadata, MlKem1024BackupCapsule, ServerCsr, format_sas,
        generate_mlkem1024_backup_keypair, generate_root_ca, issue_client_cert,
        parse_sha384_hex, sha384_hex, unwrap_master_key_mlkem1024, verify_and_sign_server_csr,
        write_secret_file,
    },
    types::{ClientRole, HealthStatus, RuntimeMode},
};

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
    /// Generate offline ML-DSA-87 Root CA and ML-KEM-1024 backup keypair on Mac
    InitCa {
        #[arg(long, default_value = "Phone-MCP Offline ML-DSA-87 Root CA")]
        cn: String,
        #[arg(long, default_value_t = 1825)]
        validity_days: u32,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Pair Mac with phone over ADB: run `phone-mcpd init-csr` on device, sign ML-DSA-87 certs, push PKI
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
        /// Verify an existing capsule locally by decapsulating with Mac's ML-KEM-1024 secret key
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
    /// Print ready-to-paste MCP client JSON configuring both `phone-readonly` and `phone-act`
    PrintMcpConfig {
        /// Path to phone-mcp-proxy binary (defaults to sibling of phone-mcp-ctl or "phone-mcp-proxy")
        #[arg(long)]
        proxy_bin: Option<PathBuf>,
        /// Path to proxy.toml (defaults to ~/.config/phone-mcp/proxy.toml)
        #[arg(long)]
        config: Option<PathBuf>,
        /// Include --auto-adb-forward in generated args
        #[arg(long, default_value_t = true)]
        auto_adb_forward: bool,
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
    let start = raw
        .find('{')
        .ok_or_else(|| anyhow::anyhow!("output did not contain a JSON object starting with '{{'"))?;
    let end = raw
        .rfind('}')
        .ok_or_else(|| anyhow::anyhow!("output did not contain a JSON object ending with '}}'"))?;
    if end < start {
        bail!("malformed JSON object boundaries in output");
    }
    Ok(&raw[start..=end])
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
                self.shell_capture(&["mkdir", "-p", parent])?;
                self.push(local, remote_dest)?;
                self.shell_capture(&["chmod", chmod_octal, remote_dest])?;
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
                let script = format!(
                    "mkdir -p {p} && chmod 700 {p} && mv {s} {d} && chown 0:0 {d} && chmod {m} {d}",
                    p = sh_single_quote(parent),
                    s = sh_single_quote(&staged),
                    d = sh_single_quote(remote_dest),
                    m = sh_single_quote(chmod_octal),
                );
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

fn load_ca(pki_dir: &Path) -> Result<(String, String, CaMetadata)> {
    let ca_cert = std::fs::read_to_string(pki_dir.join("ca-cert.pem"))
        .with_context(|| format!("CA not initialized in {} (run `phone-mcp-ctl init-ca`)", pki_dir.display()))?;
    let ca_key = std::fs::read_to_string(pki_dir.join("ca.key"))
        .with_context(|| format!("missing ca.key in {}", pki_dir.display()))?;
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
    println!("[OK] Offline ML-DSA-87 Root CA initialized in {}", pki_dir.display());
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
    let remote_bin = bin_path
        .map(str::to_string)
        .unwrap_or_else(|| paths.bin_dir.join("phone-mcpd").to_string_lossy().into_owned());
    let remote_data = paths.data_dir.to_string_lossy().into_owned();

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
    let csr: ServerCsr =
        serde_json::from_str(csr_json).context("failed to parse ServerCsr JSON from phone-mcpd init-csr")?;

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

    // 4. Write Mac proxy.toml
    let proxy_cfg_path = pki_dir
        .parent()
        .unwrap_or(pki_dir)
        .join("proxy.toml");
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
    };
    proxy_cfg.save(&proxy_cfg_path)?;

    let srv_fp = parse_sha384_hex(&srv_fp_hex)?;
    println!("[4/4] Pairing complete!");
    println!("     Server Cert SAS    : {}", format_sas(&srv_fp));
    println!("     Server SHA-384     : {srv_fp_hex}");
    println!("     Readonly SHA-384   : {ro_fp_hex}");
    println!("     Act SHA-384        : {act_fp_hex}");
    println!("     Mac proxy.toml     : {}", proxy_cfg_path.display());
    println!(
        "     Run MCP stdio      : phone-mcp-proxy stdio --endpoint readonly --config {} --auto-adb-forward",
        proxy_cfg_path.display()
    );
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
    let allowlist_path = pki_dir.join("allowed_clients.toml");
    let mut allowlist = AllowedClients::load(&allowlist_path)?;
    let removed = allowlist.revoke(sha384);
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
        if prune_old {
            allowlist.clients.retain(|c| c.role != r);
        }
        let label = format!("client-{r}");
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
        let sk_b64 = std::fs::read_to_string(pki_dir.join("backup-mlkem1024.key"))
            .context("missing backup-mlkem1024.key in PKI dir")?;
        let raw = std::fs::read_to_string(capsule_path)?;
        let capsule: MlKem1024BackupCapsule = serde_json::from_str(&raw)?;
        let recovered = unwrap_master_key_mlkem1024(&sk_b64, &capsule)?;
        let fp = sha384_hex(recovered.as_ref());
        println!(
            "[OK] Verified ML-KEM-1024 backup capsule {}: alg={}, key_sha384_prefix={}",
            capsule_path.display(),
            capsule.alg,
            &fp[..16]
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
    let remote_bin = bin_path
        .map(str::to_string)
        .unwrap_or_else(|| paths.bin_dir.join("phone-mcpd").to_string_lossy().into_owned());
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
        "[OK] Saved ML-KEM-1024 master-key backup capsule to {} (key_sha384_prefix={})",
        dest.display(),
        capsule.key_sha384_prefix
    );
    Ok(())
}

fn format_health_status_line(mode: RuntimeMode, h: &HealthStatus) -> String {
    let mut active_vds: Vec<&phone_mcp_core::types::VirtualDisplayInfo> =
        h.virtual_displays.iter().filter(|vd| vd.active).collect();
    if active_vds.is_empty() {
        if let Some(vd) = h.virtual_display.as_ref().filter(|vd| vd.active) {
            active_vds.push(vd);
        }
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
                format!(
                    "id={}({},{}x{}@{},pkg={})",
                    vd.display_id.unwrap_or(0),
                    name,
                    vd.width.unwrap_or(0),
                    vd.height.unwrap_or(0),
                    vd.dpi.unwrap_or(0),
                    vd.foreground_pkg.as_deref().unwrap_or("-")
                )
            })
            .collect();
        format!(" vds={} [{}]", active_vds.len(), items.join(", "))
    };
    format!(
        "Device ({mode}): UP daemon={} uid={} bridge_connected={} events={} rules={} capture_paused={} act_paused={} lockscreen_vd={} vd_bubble={} pqc={}/{}{}",
        h.daemon_ver,
        h.uid,
        h.bridge_connected,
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
    if let Ok((ca_cert, _, meta)) = load_ca(pki_dir) {
        let certs = phone_mcp_core::pqc::load_certs_pem(ca_cert.as_bytes())?;
        let fp = phone_mcp_core::pqc::sha384(certs[0].as_ref());
        println!("CA CN  : {} (SAS: {})", meta.cn, format_sas(&fp));
    } else {
        println!("CA     : NOT INITIALIZED (run `phone-mcp-ctl init-ca`)");
    }

    let allowlist_path = pki_dir.join("allowed_clients.toml");
    if allowlist_path.exists() {
        let al = AllowedClients::load(&allowlist_path)?;
        println!("Clients ({}):", al.clients.len());
        for c in &al.clients {
            println!("  - {:16} role={:8} sha384={}..", c.label, c.role, &c.sha384[..24.min(c.sha384.len())]);
        }
    }

    let paths = ModePaths::for_mode(mode, data_dir);
    let adb = Adb { serial };
    let health_path = paths.health_path.to_string_lossy().into_owned();
    let health_raw = match mode {
        RuntimeMode::Root => adb.shell_root(&format!("cat {}", sh_single_quote(&health_path))),
        RuntimeMode::Shell => adb.shell_capture(&["cat", &health_path]),
    };
    match health_raw {
        Ok(raw) => match extract_json_object(&raw).and_then(|j| Ok(serde_json::from_str::<HealthStatus>(j)?)) {
            Ok(h) => {
                println!("{}", format_health_status_line(mode, &h));
            }
            Err(_) => println!("Device ({mode}): raw health.json: {}", raw.trim()),
        },
        Err(e) => println!("Device ({mode}): health.json unavailable ({e})"),
    }
    Ok(())
}

fn build_mcp_config_json(proxy_bin: &Path, proxy_config: &Path, auto_adb_forward: bool) -> serde_json::Value {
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
    serde_json::json!({
        "mcpServers": {
            "phone-readonly": {
                "command": bin,
                "args": make_args("readonly")
            },
            "phone-act": {
                "command": bin,
                "args": make_args("act")
            }
        }
    })
}

fn cmd_print_mcp_config(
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
    let resolved_cfg = match config {
        Some(p) => p.to_path_buf(),
        None => pki_dir.parent().unwrap_or(pki_dir).join("proxy.toml"),
    };
    let doc = build_mcp_config_json(&resolved_bin, &resolved_cfg, auto_adb_forward);
    println!("{}", serde_json::to_string_pretty(&doc)?);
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
            proxy_bin,
            config,
            auto_adb_forward,
        } => cmd_print_mcp_config(
            &pki_dir,
            proxy_bin.as_deref(),
            config.as_deref(),
            auto_adb_forward,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::pqc::{generate_server_key_and_csr, random_bytes, wrap_master_key_mlkem1024};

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

        cmd_rotate(&dir, "all", RuntimeMode::Root, None, None, 90, 30, false, false).unwrap();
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
        cmd_backup_master_key(&dir, RuntimeMode::Root, None, None, None, None, Some(&cap_path))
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
        let doc = build_mcp_config_json(
            Path::new("/usr/local/bin/phone-mcp-proxy"),
            Path::new("/Users/test/.config/phone-mcp/proxy.toml"),
            true,
        );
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
                    active: true,
                    name: "default".into(),
                    display_id: Some(6),
                    width: Some(1080),
                    height: Some(2340),
                    dpi: Some(440),
                    foreground_pkg: Some("com.android.settings".into()),
                    idle_timeout_secs: 600,
                    allow_lockscreen_vd: false,
                },
                phone_mcp_core::types::VirtualDisplayInfo {
                    active: true,
                    name: "reader".into(),
                    display_id: Some(7),
                    width: Some(1080),
                    height: Some(2340),
                    dpi: Some(440),
                    foreground_pkg: None,
                    idle_timeout_secs: 600,
                    allow_lockscreen_vd: false,
                },
            ],
        };
        let line = format_health_status_line(RuntimeMode::Root, &health);
        assert!(line.contains("lockscreen_vd=false"));
        assert!(line.contains("vd_bubble=true"));
        assert!(line.contains("vds=2 [id=6(default,1080x2340@440,pkg=com.android.settings), id=7(reader,1080x2340@440,pkg=-)]"));
    }
}
