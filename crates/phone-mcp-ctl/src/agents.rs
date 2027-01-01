//! Enrollment is an explicit administrative operation through the phone's
//! local shell. No client certificate can approve another client over MCP.
mod qr;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use clap::{Args, Subcommand};
use phone_mcp_core::{
    config::{IdentityPolicy, ModePaths, ProxyConfig},
    enrollment::{
        AgentGrant, AgentRequest, MAX_REQUEST_BYTES, RenewalRequest, certificate_expiry,
        renewal_due, validate_name,
    },
    pqc::{
        ClientCsr, build_client_tls_config, generate_client_csr, load_certs_pem, parse_sha384_hex,
        sha384, sha384_hex, write_secret_file,
    },
    types::{ClientRole, RuntimeMode},
};
use zeroize::Zeroizing;

use super::{Adb, resolve_proxy_config_path, sh_single_quote};

#[derive(Debug, Args)]
pub struct Phone {
    #[arg(long, default_value = "root")]
    mode: RuntimeMode,
    #[arg(long)]
    serial: Option<String>,
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Operation {
    /// Display a one-use QR on this computer. Specify the local private IPv4 address and port (0 selects a free port).
    Pair {
        #[arg(long)]
        name: String,
        #[arg(long)]
        listen: std::net::SocketAddrV4,
        #[arg(long)]
        svg: Option<PathBuf>,
        /// Emit pairing progress over a private pipe to the desktop application.
        #[arg(long, requires = "svg", hide = true)]
        panel: bool,
    },
    /// Submit an ADB pairing request for approval by the unlocked Manager.
    /// Repeat with --collect after comparing the digest and approving on the phone.
    PairUsb {
        /// Require this Manager flavor. Auto-detect when omitted.
        #[arg(long)]
        mode: Option<RuntimeMode>,
        #[arg(long)]
        name: String,
        #[arg(long)]
        serial: Option<String>,
        #[arg(long)]
        collect: bool,
        /// Panel-only. Check the original request without submitting it. Without
        /// --collect this only reports availability, never installing credentials.
        #[arg(long, hide = true, value_name = "SHA384")]
        check: Option<String>,
    },
    /// Request an owner-preauthorized renewal over the pinned Act channel if due.
    Sync {
        /// Use an existing loopback forward for this call only. Keeps the configured server pin.
        #[arg(long)]
        forwarded_port: Option<std::num::NonZeroU16>,
        /// Accept a private IPv4 hint from the owner Gateway on stdin (four octets).
        #[arg(long, hide = true, conflicts_with = "forwarded_port")]
        lan_ip_stdin: bool,
    },
    /// Replace both leaves' application and renewal permissions as phone owner.
    Policy {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
        /// Current Act certificate SHA-384 fingerprint.
        #[arg(long)]
        sha384: String,
        /// Exact package, repeat for each app.
        #[arg(long = "package", required_unless_present_any = ["all_apps", "no_apps"])]
        packages: Vec<String>,
        /// Inherit the global gates.
        #[arg(long, conflicts_with_all = ["packages", "no_apps"])]
        all_apps: bool,
        #[arg(long, conflicts_with = "packages")]
        no_apps: bool,
        /// Allow renewal over Act only in the last seven days.
        #[arg(long)]
        auto_renew: bool,
    },
    /// Rotate the phone identity after comparing its CURRENT fingerprint.
    RotateServer {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        sha384: String,
    },
    /// Update this profile after checking the NEW fingerprint in Manager. The CA is unchanged.
    TrustServer {
        #[arg(long)]
        sha384: String,
    },
    /// Create a new phone-local CA and server identity in an EMPTY PKI directory.
    Init {
        #[command(flatten)]
        phone: Phone,
    },
    /// Generate private keys here and export only a public request.
    Request {
        #[arg(long)]
        name: String,
    },
    /// Stage a same-key request for the phone owner to rename this paired identity.
    RenameRequest {
        /// New identity name.
        #[arg(long)]
        name: String,
    },
    /// As phone owner, approve one public request after checking its digest.
    Approve {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        sha384: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Stage a public request for approval in Prism Manager on the phone.
    Submit {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
        #[arg(long)]
        request: PathBuf,
        #[arg(long)]
        sha384: String,
    },
    /// Fetch a public grant after approval. Supply the original request digest.
    Collect {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
        #[arg(long)]
        output: PathBuf,
    },
    /// Renew this computer's paired identity certificates over administrative ADB.
    Renew {
        #[command(flatten)]
        phone: Phone,
        /// Skip phone administration unless a certificate expires within seven days.
        #[arg(long)]
        if_due: bool,
    },
    /// Install an approved bundle after checking the digest from the phone owner.
    Install {
        #[arg(long)]
        grant: PathBuf,
        /// Recover a renewed public grant with the existing keys and trust anchors.
        #[arg(long)]
        renewal: bool,
        /// Finish the exact staged rename, preserving profile paths and trust anchors.
        #[arg(long, conflicts_with = "renewal")]
        rename: bool,
        #[arg(long)]
        sha384: String,
    },
    /// Owner shortcut for a trusted computer with administrative ADB access.
    Enroll {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
    },
    /// List only paired identity names and their roles, using local phone administration.
    List {
        #[command(flatten)]
        phone: Phone,
    },
    /// Revoke both certificates of one paired identity without affecting the others.
    Revoke {
        #[command(flatten)]
        phone: Phone,
        #[arg(long)]
        name: String,
    },
}

impl Phone {
    fn invoke(&self, args: &str, input: &[u8]) -> Result<String> {
        let paths = ModePaths::for_mode(self.mode, self.data_dir.as_deref());
        let cmd = format!(
            "{} --mode {} --data-dir {} authority {args}",
            sh_single_quote(&paths.bin_dir.join("phone-mcpd").to_string_lossy()),
            self.mode,
            sh_single_quote(&paths.data_dir.to_string_lossy()),
        );
        let adb = Adb {
            serial: self.serial.as_deref(),
        };
        let script = match self.mode {
            RuntimeMode::Root => format!("su -c {}", sh_single_quote(&cmd)),
            RuntimeMode::Shell => {
                super::shell::require_shell(&adb)?;
                cmd
            }
        };
        let mut child = adb
            .base()
            .args(["shell", "-T", &script])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("start adb shell")?;
        let write = child.stdin.take().unwrap().write_all(input);
        let result = child.wait_with_output()?;
        ensure!(
            result.status.success(),
            "phone administration failed: {}",
            String::from_utf8_lossy(&result.stderr).trim()
        );
        write?;
        Ok(String::from_utf8(result.stdout)?)
    }

    fn approve(&self, name: &str, digest: &str, request: &[u8]) -> Result<Vec<u8>> {
        validate_name(name)?;
        verify_digest(request, digest)?;
        ensure!(request.len() <= MAX_REQUEST_BYTES, "request too large");
        let output = self.invoke(
            &format!("approve --name {name} --sha384 {}", sha384_hex(request)),
            request,
        )?;
        let grant: AgentGrant = serde_json::from_str(&output)?;
        ensure!(
            grant.name == name && grant.request_sha384 == sha384_hex(request),
            "unexpected grant"
        );
        Ok(serde_json::to_vec_pretty(&grant)?)
    }
}

fn verify_digest(raw: &[u8], digest: &str) -> Result<()> {
    ensure!(
        sha384(raw) == parse_sha384_hex(digest)?,
        "file digest mismatch"
    );
    Ok(())
}

/// Resolve the selected device once. Both steps must target the same ADB
/// device, and neither is allowed to issue a grant on the owner's behalf.
fn pair_usb(
    pki: &Path,
    name: &str,
    serial: Option<String>,
    required_mode: Option<RuntimeMode>,
    collect: bool,
    check: Option<&str>,
) -> Result<()> {
    validate_name(name)?;
    let submit = !collect && check.is_none();
    ensure!(
        !resolve_proxy_config_path(pki, None).try_exists()?,
        "profile already installed"
    );
    let out = Adb {
        serial: serial.as_deref(),
    }
    .base()
    .arg("get-serialno")
    .output()?;
    let target = std::str::from_utf8(&out.stdout)?.trim();
    ensure!(
        out.status.success()
            && !target.is_empty()
            && serial.as_deref().is_none_or(|chosen| chosen == target)
            && target != "unknown"
            && !target.starts_with('-')
            && !target.contains(char::is_whitespace),
        "select one authorized device with --serial"
    );
    let file = pki.join("request.json");
    let raw = if submit && !file.try_exists()? {
        request(pki, name)?
    } else {
        fs::read(&file)?
    };
    ensure!(
        raw.len() <= MAX_REQUEST_BYTES
            && serde_json::from_slice::<AgentRequest>(&raw)?.name == name,
        "invalid local pairing request"
    );
    let digest = sha384_hex(&raw);
    let pending = pki.join("usb.pending");
    let binding = format!("{}\n{digest}", sha384_hex(target.as_bytes()));
    if let Some(expected) = check {
        ensure!(digest == expected, "the displayed request has changed");
    }
    let existing = if !submit || pending.try_exists()? {
        let saved = fs::read_to_string(&pending)?;
        Some(if saved == binding {
            RuntimeMode::Root
        } else {
            ensure!(
                saved == format!("shell\n{binding}"),
                "different device or request"
            );
            RuntimeMode::Shell
        })
    } else {
        None
    };
    // Pick one authority from the installed Manager. Never retry a failed
    // submission through the other privilege level, even on the same phone.
    let mode = super::shell::manager_mode(&Adb {
        serial: Some(target),
    })?;
    ensure!(
        required_mode.is_none_or(|m| mode == m) && existing.is_none_or(|m| mode == m),
        "Manager flavor changed"
    );
    let phone = Phone {
        mode,
        serial: Some(target.to_owned()),
        data_dir: None,
    };
    if submit {
        let binding = match mode {
            RuntimeMode::Root => binding,
            RuntimeMode::Shell => format!("shell\n{binding}"),
        };
        write_secret_file(&pending, binding.as_bytes())?;
        phone.invoke(&format!("submit --name {name} --sha384 {digest}"), &raw)?;
        println!("READY {digest}");
    } else {
        let response = phone.invoke(&format!("collect --name {name} --sha384 {digest}"), &[]);
        // Older phones return the same nonzero status for pending and declined.
        // Only a valid reply for this exact request can advance the panel.
        if !collect && response.is_err() {
            println!("UNAVAILABLE");
            return Ok(());
        }
        let response = response?;
        let grant: AgentGrant = serde_json::from_str(&response)?;
        ensure!(
            grant.name == name && grant.request_sha384 == digest,
            "unexpected grant"
        );
        if !collect {
            println!("APPROVED");
            return Ok(());
        }
        install(
            pki,
            response.as_bytes(),
            &sha384_hex(response.as_bytes()),
            phone.serial,
            Install::New,
        )?;
        let _ = fs::remove_file(pending);
    }
    Ok(())
}

fn request(pki: &Path, name: &str) -> Result<Vec<u8>> {
    validate_name(name)?;
    ensure!(
        !resolve_proxy_config_path(pki, None).try_exists()?,
        "profile already paired, choose a separate --pki-dir"
    );
    phone_mcp_core::pqc::create_private_dir_all(pki)?;
    let lock = fs::File::open(pki)?;
    lock.try_lock().context("another enrollment is running")?;
    ensure!(
        fs::read_dir(pki)?.next().is_none(),
        "use a new empty PKI directory for each identity"
    );
    let (ro_key, readonly) = generate_client_csr(name, ClientRole::Readonly)?;
    let (act_key, act) = generate_client_csr(name, ClientRole::Act)?;
    let bytes = serde_json::to_vec_pretty(&AgentRequest {
        name: name.into(),
        readonly,
        act,
    })?;
    write_secret_file(&pki.join("client-readonly.key"), ro_key.as_bytes())?;
    write_secret_file(&pki.join("client-act.key"), act_key.as_bytes())?;
    write_secret_file(&pki.join("request.json"), &bytes)?;
    Ok(bytes)
}

const RENAME_PENDING: &str = "rename.pending";

fn rename_request(pki: &Path, name: &str) -> Result<()> {
    validate_name(name)?;
    let lock = fs::File::open(pki)?;
    lock.try_lock().context("another enrollment is running")?;
    let pending = pki.join(RENAME_PENDING);
    ensure!(
        !pending.try_exists()? && !pki.join("renewal.pending").try_exists()?,
        "resolve the previous rename or renewal first"
    );
    let cfg = ProxyConfig::load(&resolve_proxy_config_path(pki, None))?;
    let current: AgentRequest = serde_json::from_slice(&fs::read(pki.join("request.json"))?)?;
    validate_name(&current.name)?;
    ensure!(current.name != name, "identity name unchanged");
    let create = |role: ClientRole, cert: &Path| -> Result<_> {
        let key = Zeroizing::new(fs::read_to_string(pki.join(format!("client-{role}.key")))?);
        let csr = ClientCsr::for_existing_key(name, role, &key)?;
        let pem = fs::read(cert)?;
        ensure!(csr.matches_leaf_key(&pem)?, "profile key mismatch");
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
        ensure!(
            certificate_expiry(&pem)? > now.as_secs() as i64,
            "expired identity"
        );
        Ok((csr, sha384_hex(load_certs_pem(&pem)?[0].as_ref())))
    };
    let (readonly, _) = create(ClientRole::Readonly, &cfg.readonly_cert_path)?;
    let (act, pin) = create(
        ClientRole::Act,
        cfg.act_cert_path.as_deref().context("missing Act")?,
    )?;
    let raw = serde_json::to_vec_pretty(&AgentRequest {
        name: name.into(),
        readonly,
        act,
    })?;
    write_secret_file(&pending, &raw)?;
    println!(
        "Rename {} to {name}\nAct SHA-384 {pin}\nPublic request {}\nRequest SHA-384 {}",
        current.name,
        pending.display(),
        sha384_hex(&raw)
    );
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Install {
    New,
    Renewal,
    Rename,
}

fn install(
    pki: &Path,
    raw: &[u8],
    digest: &str,
    serial: Option<String>,
    kind: Install,
) -> Result<()> {
    let lock = fs::File::open(pki)?;
    lock.try_lock().context("another enrollment is running")?;
    install_locked(pki, raw, digest, serial, kind)
}

fn install_locked(
    pki: &Path,
    raw: &[u8],
    digest: &str,
    serial: Option<String>,
    kind: Install,
) -> Result<()> {
    verify_digest(raw, digest)?;
    let grant: AgentGrant = serde_json::from_slice(raw)?;
    let pki = fs::canonicalize(pki)?;
    let config = resolve_proxy_config_path(&pki, None);
    if kind != Install::New {
        let cfg = ProxyConfig::load(&config)?;
        ensure!(
            cfg.server_cert_sha384 == grant.server_cert_sha384
                && cfg.server_name == grant.server_name
                && cfg.adb_port == grant.port
                && fs::read(&cfg.ca_cert_path)? == grant.ca_cert_pem.as_bytes(),
            "renewal must not replace the pinned server or CA"
        );
    } else {
        ensure!(!config.try_exists()?, "profile already paired");
    }
    let pending = pki.join(RENAME_PENDING);
    ensure!(
        pending.try_exists()? == (kind == Install::Rename),
        "rename status does not match, check rename.pending and --rename"
    );
    let original = if kind == Install::Rename {
        ensure!(
            !pki.join("renewal.pending").try_exists()?,
            "resolve the pending renewal first"
        );
        fs::read(&pending)?
    } else {
        fs::read(pki.join("request.json"))?
    };
    verify_digest(&original, &grant.request_sha384)?;
    let req: AgentRequest = serde_json::from_slice(&original)?;
    ensure!(req.name == grant.name && grant.port > 0, "invalid grant");
    let server_pin = parse_sha384_hex(&grant.server_cert_sha384)?;
    for (role, cert) in [
        ("readonly", &grant.readonly_cert_pem),
        ("act", &grant.act_cert_pem),
    ] {
        let key = Zeroizing::new(fs::read(pki.join(format!("client-{role}.key")))?);
        build_client_tls_config(
            grant.ca_cert_pem.as_bytes(),
            cert.as_bytes(),
            &key,
            server_pin,
        )
        .context("certificate does not match the local key")?;
    }
    if kind == Install::New {
        write_secret_file(&pki.join("ca-cert.pem"), grant.ca_cert_pem.as_bytes())?;
    }
    write_secret_file(
        &pki.join("client-readonly-cert.pem"),
        grant.readonly_cert_pem.as_bytes(),
    )?;
    write_secret_file(
        &pki.join("client-act-cert.pem"),
        grant.act_cert_pem.as_bytes(),
    )?;
    if kind == Install::Rename {
        // The pending request survives interrupted certificate writes. Reinstall
        // the collected grant in that case, never submit the rename again.
        fs::rename(pending, pki.join("request.json"))?;
        println!(
            "Renamed paired identity to {}. Reconnect open clients.",
            grant.name
        );
        return Ok(());
    }
    if kind == Install::Renewal {
        // Both new leaves have been installed, including after manual grant recovery.
        let _ = fs::remove_file(pki.join("renewal.pending"));
        println!(
            "Renewed certificates for identity {}. Reconnect any open clients.",
            grant.name
        );
        return Ok(());
    }
    ProxyConfig {
        target_addr: format!("127.0.0.1:{}", grant.port),
        server_name: grant.server_name,
        server_cert_sha384: grant.server_cert_sha384,
        ca_cert_path: pki.join("ca-cert.pem"),
        readonly_cert_path: pki.join("client-readonly-cert.pem"),
        readonly_key_path: pki.join("client-readonly.key"),
        act_cert_path: Some(pki.join("client-act-cert.pem")),
        act_key_path: Some(pki.join("client-act.key")),
        adb_serial: serial,
        adb_port: grant.port,
    }
    .save(&config)?;
    println!(
        "Installed paired identity {} in {}",
        grant.name,
        config.display()
    );
    Ok(())
}

fn renew(pki: &Path, phone: Phone, if_due: bool) -> Result<()> {
    let lock = fs::File::open(pki)?;
    lock.try_lock().context("another enrollment is running")?;
    ensure!(
        !pki.join(RENAME_PENDING).try_exists()?,
        "resolve the pending rename first"
    );
    let config = ProxyConfig::load(&resolve_proxy_config_path(pki, None))?;
    let renewal = RenewalRequest {
        request: fs::read_to_string(pki.join("request.json"))?,
        readonly_cert_pem: fs::read_to_string(pki.join("client-readonly-cert.pem"))?,
        act_cert_pem: fs::read_to_string(pki.join("client-act-cert.pem"))?,
    };
    let expires = certificate_expiry(renewal.readonly_cert_pem.as_bytes())?
        .min(certificate_expiry(renewal.act_cert_pem.as_bytes())?);
    if if_due && !renewal_due(expires) {
        println!("Identity certificates are valid for more than seven days.");
        return Ok(());
    }
    let ca = fs::read(&config.ca_cert_path)?;
    let server_pin = parse_sha384_hex(&config.server_cert_sha384)?;
    for (role, pem) in [
        ("readonly", &renewal.readonly_cert_pem),
        ("act", &renewal.act_cert_pem),
    ] {
        let key = Zeroizing::new(fs::read(pki.join(format!("client-{role}.key")))?);
        build_client_tls_config(&ca, pem.as_bytes(), &key, server_pin)?;
    }
    let response = phone.invoke("renew", &serde_json::to_vec(&renewal)?)?;
    let digest = sha384_hex(response.as_bytes());
    install_locked(pki, response.as_bytes(), &digest, None, Install::Renewal)
        .context("recover the current grant using agent collect and agent install --renewal")
}

fn renew_remote(
    pki: &Path,
    forwarded_port: Option<std::num::NonZeroU16>,
    lan_ip_stdin: bool,
) -> Result<()> {
    let lock = fs::File::open(pki)?;
    lock.lock()?;
    ensure!(
        !pki.join(RENAME_PENDING).try_exists()?,
        "resolve the pending rename first"
    );
    let cfg = ProxyConfig::load(&resolve_proxy_config_path(pki, None))?;
    let addr = if lan_ip_stdin {
        let mut bytes = [0_u8; 4];
        std::io::stdin().read_exact(&mut bytes)?;
        let ip = std::net::Ipv4Addr::from(bytes);
        let target: std::net::SocketAddr = cfg.target_addr.parse()?;
        let port = if target.ip().is_loopback() {
            cfg.adb_port
        } else {
            target.port()
        };
        ensure!(ip.is_private() && port >= 1024, "invalid LAN target");
        std::net::SocketAddrV4::new(ip, port).to_string()
    } else if let Some(port) = forwarded_port {
        let configured: std::net::SocketAddr = cfg.target_addr.parse()?;
        ensure!(
            configured.ip().is_loopback(),
            "forwarding requires a local profile"
        );
        format!("127.0.0.1:{port}")
    } else {
        cfg.target_addr.clone()
    };
    let req = RenewalRequest {
        request: fs::read_to_string(pki.join("request.json"))?,
        act_cert_pem: fs::read_to_string(cfg.act_cert_path.as_ref().context("missing Act")?)?,
        readonly_cert_pem: fs::read_to_string(&cfg.readonly_cert_path)?,
    };
    if !renewal_due(
        certificate_expiry(req.readonly_cert_pem.as_bytes())?
            .min(certificate_expiry(req.act_cert_pem.as_bytes())?),
    ) {
        println!("Not due for renewal.");
        return Ok(());
    }
    // An interrupted POST may have rotated the phone's pins. Never replay it
    // on the next timer tick or process restart. Offline dials leave no marker.
    let pending = pki.join("renewal.pending");
    ensure!(
        !pending.try_exists()?,
        "previous renewal outcome unknown, check the phone and recover the grant before retrying"
    );
    let key = Zeroizing::new(fs::read_to_string(
        cfg.act_key_path.as_ref().context("missing Act key")?,
    )?);
    let tls = build_client_tls_config(
        &fs::read(&cfg.ca_cert_path)?,
        req.act_cert_pem.as_bytes(),
        key.as_bytes(),
        parse_sha384_hex(&cfg.server_cert_sha384)?,
    )?;
    let signer = phone_mcp_core::pqc::ActRequestSigner::from_pem(&key)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (status, body) = rt.block_on(async {
        tokio::time::timeout(std::time::Duration::from_secs(12), async {
            let io = tokio::net::TcpStream::connect(addr).await?;
            super::send_signed_post_over_io(
                io,
                tls,
                &cfg.server_name,
                &signer,
                "/internal/agent/renew",
                serde_json::to_vec(&req)?.into(),
                || write_secret_file(&pending, b"awaiting signed renewal result\n"),
            )
            .await
        })
        .await
    })??;
    if status.is_client_error() {
        fs::remove_file(pending)?;
    }
    ensure!(
        status.is_success(),
        "phone denied renewal, check owner permission and validity"
    );
    install_locked(
        pki,
        body.as_bytes(),
        &sha384_hex(body.as_bytes()),
        None,
        Install::Renewal,
    )
}

pub fn run(pki: &Path, operation: Operation) -> Result<()> {
    match operation {
        Operation::PairUsb {
            mode,
            name,
            serial,
            collect,
            check,
        } => pair_usb(pki, &name, serial, mode, collect, check.as_deref())?,
        Operation::Pair {
            name,
            listen,
            svg,
            panel,
        } => qr::run(pki, &name, listen, svg.as_deref(), panel)?,
        Operation::Sync {
            forwarded_port,
            lan_ip_stdin,
        } => renew_remote(pki, forwarded_port, lan_ip_stdin)?,
        Operation::Policy {
            phone,
            name,
            sha384,
            packages,
            all_apps,
            auto_renew,
            ..
        } => {
            validate_name(&name)?;
            let pin = phone_mcp_core::pqc::hex_encode(&parse_sha384_hex(&sha384)?);
            let policy = IdentityPolicy {
                packages: (!all_apps).then_some(packages),
                auto_renew,
                ..Default::default()
            };
            policy.validate()?;
            phone.invoke(
                &format!("policy --name {name} --sha384 {pin}"),
                &serde_json::to_vec(&policy)?,
            )?;
            println!("Updated {name}. Reconnect open clients.");
        }
        Operation::RotateServer { phone, sha384 } => {
            let sha384 = phone_mcp_core::pqc::hex_encode(&parse_sha384_hex(&sha384)?);
            let new = phone.invoke(&format!("rotate-server --sha384 {sha384}"), &[])?;
            parse_sha384_hex(new.trim())?;
            println!("New server SHA-384 {}", new.trim());
        }
        Operation::TrustServer { sha384 } => {
            let pin = phone_mcp_core::pqc::hex_encode(&parse_sha384_hex(&sha384)?);
            let path = resolve_proxy_config_path(pki, None);
            let mut cfg = ProxyConfig::load(&path)?;
            cfg.server_cert_sha384 = pin;
            cfg.save(&path)?;
            println!("Updated only the server pin. Restart open clients.");
        }
        Operation::Init { phone } => {
            phone.invoke("init", &[])?;
        }
        Operation::Request { name } => {
            let bytes = request(pki, &name)?;
            println!(
                "Public request {}\nSHA-384 {}",
                pki.join("request.json").display(),
                sha384_hex(&bytes)
            );
        }
        Operation::RenameRequest { name } => rename_request(pki, &name)?,
        Operation::Approve {
            phone,
            name,
            request,
            sha384,
            output,
        } => {
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)?;
            let grant = match fs::read(&request)
                .context("read request")
                .and_then(|raw| phone.approve(&name, &sha384, &raw))
            {
                Ok(grant) => grant,
                Err(e) => {
                    drop(file);
                    let _ = fs::remove_file(&output);
                    return Err(e);
                }
            };
            file.write_all(&grant)?;
            file.sync_all()?;
            println!(
                "Public grant {}\nSHA-384 {}",
                output.display(),
                sha384_hex(&grant)
            );
        }
        Operation::Submit {
            phone,
            name,
            request,
            sha384,
        } => {
            validate_name(&name)?;
            let raw = fs::read(request)?;
            ensure!(raw.len() <= MAX_REQUEST_BYTES, "request too large");
            verify_digest(&raw, &sha384)?;
            let digest = sha384_hex(&raw);
            phone.invoke(&format!("submit --name {name} --sha384 {digest}"), &raw)?;
            println!("Review {name} in Prism Manager. Request SHA-384 {digest}");
        }
        Operation::Collect {
            phone,
            name,
            sha384,
            output,
        } => {
            validate_name(&name)?;
            let digest = phone_mcp_core::pqc::hex_encode(&parse_sha384_hex(&sha384)?);
            let response =
                phone.invoke(&format!("collect --name {name} --sha384 {digest}"), &[])?;
            let grant: AgentGrant = serde_json::from_str(&response)?;
            ensure!(
                grant.name == name && grant.request_sha384 == digest,
                "unexpected grant"
            );
            let raw = serde_json::to_vec_pretty(&grant)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&output)?;
            file.write_all(&raw)?;
            file.sync_all()?;
            println!(
                "Public grant {}\nSHA-384 {}",
                output.display(),
                sha384_hex(&raw)
            );
        }
        Operation::Renew { phone, if_due } => renew(pki, phone, if_due)?,
        Operation::Install {
            grant,
            sha384,
            renewal,
            rename,
        } => {
            let kind = if rename {
                Install::Rename
            } else if renewal {
                Install::Renewal
            } else {
                Install::New
            };
            install(pki, &fs::read(grant)?, &sha384, None, kind)?;
        }

        Operation::Enroll { phone, name } => {
            let path = pki.join("request.json");
            let raw = if path.try_exists()? {
                ensure!(
                    !resolve_proxy_config_path(pki, None).try_exists()?,
                    "profile already paired"
                );
                let raw = fs::read(path)?;
                let old: AgentRequest = serde_json::from_slice(&raw)?;
                ensure!(
                    old.name == name,
                    "existing request belongs to a different identity"
                );
                raw
            } else {
                request(pki, &name)?
            };
            let grant = phone.approve(&name, &sha384_hex(&raw), &raw)?;
            install(pki, &grant, &sha384_hex(&grant), phone.serial, Install::New)?;
        }
        Operation::List { phone } => print!("{}", phone.invoke("list", &[])?),
        Operation::Revoke { phone, name } => {
            validate_name(&name)?;
            phone.invoke(&format!("revoke --name {name}"), &[])?;
            println!("Revoked {name}");
        }
    }
    Ok(())
}
