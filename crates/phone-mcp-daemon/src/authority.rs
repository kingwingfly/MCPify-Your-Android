//! Phone-local administrative commands. Manager decisions run in a short-lived child. The serving process never loads the signing key.
use std::{fs, io::Read};

use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use phone_mcp_core::{
    config::{
        AgentApproval, AllowedClientEntry, AllowedClients, DEFAULT_SERVER_NAME, DaemonConfig,
        IdentityPolicy, ModePaths,
    },
    enrollment::{
        AgentGrant, AgentRequest, MAX_REQUEST_BYTES, RenewalRequest, certificate_expiry,
        validate_name,
    },
    pqc::{
        CaMetadata, approve_client_csr, generate_root_ca, generate_server_key_and_csr,
        load_certs_pem, parse_sha384_hex, sha384, sha384_hex, verify_and_sign_server_csr,
        write_secret_file,
    },
    types::ClientRole,
};
use zeroize::Zeroizing;

#[derive(Debug, Subcommand)]
pub enum Operation {
    /// Provision a NEW, empty PKI. Existing keys and pairings are never overwritten.
    Init,
    /// Approve the exact public request supplied on stdin for a virtual-display-only agent.
    Approve {
        #[arg(long, default_value = "client", value_parser = parse_approval)]
        approval: AgentApproval,
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
    },
    /// Queue a public request for review on the phone.
    Submit {
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
    },
    /// Decide the exact request or current certificate selected by the owner.
    Decide {
        #[arg(long, default_value = "client", value_parser = parse_approval)]
        approval: AgentApproval,
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
        #[arg(long)]
        action: Decision,
    },
    /// Export the public grant for a previously reviewed request.
    Collect {
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
    },
    /// Renew the same key pair without changing the agent's display scope.
    Renew,
    /// Rename a current pair using a same-key public request on stdin. Local owner only.
    Rename {
        #[arg(long)]
        name: String,
        #[arg(long)]
        new_name: String,
        /// Current Act certificate fingerprint.
        #[arg(long)]
        sha384: String,
        #[arg(long)]
        request_sha384: String,
    },
    /// Replace the server identity after comparing the current fingerprint.
    RotateServer {
        #[arg(long)]
        sha384: String,
    },
    /// Set both leaves of an exact agent to the policy supplied on stdin.
    Policy {
        #[arg(long)]
        set_approval: bool,
        #[arg(long)]
        name: String,
        #[arg(long)]
        sha384: String,
    },
    /// Sign only a preauthorized, due renewal of an authenticated Act leaf.
    RenewDue {
        #[arg(long)]
        sha384: String,
    },
    /// List registered agent names and roles.
    List,
    /// Remove both certificate pins of a single agent.
    Revoke {
        #[arg(long)]
        name: String,
    },
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Decision {
    Approve,
    Reject,
    Revoke,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalDecision {
    name: String,
    sha384: String,
    action: Decision,
    #[serde(default = "pair_only")]
    approval: AgentApproval,
}

fn pair_only() -> AgentApproval {
    AgentApproval::Disabled
}

fn parse_approval(value: &str) -> std::result::Result<AgentApproval, String> {
    serde_json::from_value(value.into()).map_err(|_| "invalid approval mode".into())
}

pub(crate) fn approval_arg(mode: AgentApproval) -> &'static str {
    match mode {
        AgentApproval::Phone => "phone",
        AgentApproval::AllowedApps => "allowed_apps",
        AgentApproval::ReadOnly => "read_only",
        AgentApproval::Client => "client",
        AgentApproval::Disabled => "disabled",
    }
}

/// Keep signing in the short-lived local administration process. Never accept
/// shell arguments, paths, or a CSR from the WebView.
pub async fn apply_local_decision(
    paths: &ModePaths,
    mode: phone_mcp_core::types::RuntimeMode,
    choice: LocalDecision,
) -> Result<()> {
    validate_name(&choice.name)?;
    parse_sha384_hex(&choice.sha384)?;
    ensure!(choice.approval == AgentApproval::Disabled, "PAIR_ONLY");
    let action = match choice.action {
        Decision::Approve => "approve",
        Decision::Reject => "reject",
        Decision::Revoke => "revoke",
    };
    local_command(
        paths,
        mode,
        &[
            "decide",
            "--approval",
            approval_arg(choice.approval),
            "--action",
            action,
            "--name",
            &choice.name,
            "--sha384",
            &choice.sha384,
        ],
        &[],
    )
    .await?;
    Ok(())
}

/// Release the directory lock at the end of the critical section. A concurrent
/// fork can retain the open file description until exec, delaying close-based
/// release even after this process has dropped its copy of the descriptor.
pub(crate) struct PkiLock<'a>(&'a fs::File);

impl<'a> PkiLock<'a> {
    pub(crate) fn acquire(dir: &'a fs::File) -> std::result::Result<Self, fs::TryLockError> {
        dir.try_lock()?;
        Ok(Self(dir))
    }
}

impl Drop for PkiLock<'_> {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

pub fn run(paths: &ModePaths, operation: Operation) -> Result<()> {
    crate::sys_unix::disable_core_dumps()?;
    paths.ensure_dirs()?;
    let dir = fs::File::open(&paths.pki_dir)?;
    let _lock = PkiLock::acquire(&dir).context("another local PKI update is running")?;
    if !matches!(operation, Operation::Init) {
        ensure!(
            paths.pki_dir.join("authority.json").is_file(),
            "phone-managed PKI required"
        );
    }
    match operation {
        Operation::Init => init(paths),
        Operation::Approve {
            name,
            sha384,
            approval,
        } => {
            let grant = approve(paths, &name, &sha384, &input(MAX_REQUEST_BYTES)?, approval)?;
            println!("{}", serde_json::to_string(&grant)?);
            Ok(())
        }
        Operation::Submit { name, sha384 } => {
            submit(paths, &name, &sha384, &input(MAX_REQUEST_BYTES)?)
        }
        Operation::Decide {
            name,
            sha384,
            action,
            approval,
        } => decide(paths, &name, &sha384, action, approval),
        Operation::Collect { name, sha384 } => {
            println!(
                "{}",
                serde_json::to_string(&collect(paths, &name, &sha384)?)?
            );
            Ok(())
        }
        Operation::Renew => {
            let renewal = serde_json::from_slice(&input(3 * MAX_REQUEST_BYTES)?)?;
            let grant = renew(paths, renewal)?;
            println!("{}", serde_json::to_string(&grant)?);
            Ok(())
        }
        Operation::Rename {
            name,
            new_name,
            sha384,
            request_sha384,
        } => {
            let grant = rename(
                paths,
                &name,
                &new_name,
                &sha384,
                &request_sha384,
                &input(MAX_REQUEST_BYTES)?,
            )?;
            println!("{}", serde_json::to_string(&grant)?);
            Ok(())
        }
        Operation::RotateServer { sha384 } => {
            rotate_server(paths, &sha384)?;
            println!("{}", server_pin(paths)?);
            Ok(())
        }
        Operation::Policy {
            name,
            sha384,
            set_approval,
        } => {
            let mut policy: IdentityPolicy = serde_json::from_slice(&input(32768)?)?;
            // A local app-policy edit preserves independent permissions.
            {
                let clients = AllowedClients::load(&paths.allowed_clients_path)?;
                let current = &active(&clients, &name, ClientRole::Act)?.policy;
                if current.permissions.is_some() {
                    anyhow::ensure!(
                        policy.packages == current.packages && !set_approval,
                        "edit scoped permissions in Manager"
                    );
                    let renew = policy.auto_renew;
                    policy = current.clone();
                    policy.auto_renew = renew;
                }
                if !set_approval {
                    policy.approval = current.approval;
                }
                anyhow::ensure!(
                    policy.shared_threads.is_empty()
                        || policy.shared_threads == current.shared_threads,
                    "manage message memberships in Manager"
                );
                policy.shared_threads.clone_from(&current.shared_threads);
                if policy.display_access.is_none() && policy.acknowledge.is_none() {
                    policy.display_access = current.display_access;
                    if current.acknowledge.is_some() || current.shared_threads.is_empty() {
                        policy.acknowledge = Some(
                            current.can_ack()
                                && !policy.shared_threads.is_empty()
                                && policy.approval != AgentApproval::ReadOnly,
                        );
                    }
                }
            }
            update_policy(paths, &name, &sha384, policy)
        }
        Operation::RenewDue { sha384 } => {
            let req: RenewalRequest = serde_json::from_slice(&input(3 * MAX_REQUEST_BYTES)?)?;
            let grant = renew_due(paths, &sha384, req)?;
            println!("{}", serde_json::to_string(&grant)?);
            Ok(())
        }
        Operation::List => {
            let clients = AllowedClients::load(&paths.allowed_clients_path)?;
            for entry in &clients.clients {
                println!("{} {}", entry.label, entry.role);
            }
            Ok(())
        }
        Operation::Revoke { name } => revoke(paths, &name),
    }
}

pub fn server_pin(paths: &ModePaths) -> Result<String> {
    leaf_pin(&fs::read_to_string(&paths.server_cert_path)?)
}

fn update_policy(paths: &ModePaths, name: &str, pin: &str, policy: IdentityPolicy) -> Result<()> {
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let revision = active(&clients, name, ClientRole::Act)?.policy.revision();
    save_policy_locked(paths, &mut clients, name, pin, revision, policy)
}

/// Called only while the phone PKI directory is locked. Publish the two leaves
/// together. A fresh revision invalidates old forms and cached MCP sessions.
pub(crate) fn save_policy_locked(
    paths: &ModePaths,
    clients: &mut AllowedClients,
    name: &str,
    pin: &str,
    revision: u64,
    mut policy: IdentityPolicy,
) -> Result<()> {
    let current = clients
        .find_by_sha384(&parse_sha384_hex(pin)?)
        .filter(|c| c.role == ClientRole::Act && c.label == name)
        .context("AGENT_INACTIVE")?;
    ensure!(current.policy.revision() == revision, "POLICY_CHANGED");
    policy.revision = Some(
        revision
            .checked_add(1)
            .context("policy revision exhausted")?,
    );
    policy.validate()?;
    for leaf in clients
        .clients
        .iter_mut()
        .filter(|c| c.act_pin.eq_ignore_ascii_case(pin))
    {
        leaf.policy.clone_from(&policy);
    }
    clients.save(&paths.allowed_clients_path)
}

fn renew_due(paths: &ModePaths, pin: &str, req: RenewalRequest) -> Result<AgentGrant> {
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let client = clients
        .find_by_sha384(&parse_sha384_hex(pin)?)
        .context("agent inactive")?;
    let expiry = client.expires_at.context("missing expiry")?;
    ensure!(
        client.role == ClientRole::Act
            && client.policy.auto_renew
            && crate::state::now_epoch_ms() / 1000 < expiry
            && phone_mcp_core::enrollment::renewal_due(expiry)
            && leaf_pin(&req.act_cert_pem)? == pin,
        "renewal not authorized or not due"
    );
    renew(paths, req)
}

// A pending key named after the new leaf makes the atomic certificate rename the
// commit point. A power loss during promotion still leaves a matching key.
pub fn server_key(paths: &ModePaths, cert: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
    let pin = sha384_hex(load_certs_pem(cert)?[0].as_ref());
    let pending = paths.pki_dir.join(format!("server-{pin}.key"));
    Ok(Zeroizing::new(fs::read(if pending.try_exists()? {
        &pending
    } else {
        &paths.server_key_path
    })?))
}

fn rotate_server(paths: &ModePaths, current: &str) -> Result<()> {
    ensure!(current == server_pin(paths)?, "server identity changed");
    let config = DaemonConfig::load_or_default(&paths.config_path)?;
    let ca = Zeroizing::new(fs::read_to_string(paths.pki_dir.join("authority.key"))?);
    let meta = serde_json::from_slice(&fs::read(paths.pki_dir.join("authority.json"))?)?;
    let name = config.server_name;
    let (key, csr) = generate_server_key_and_csr(
        &name,
        &[name.clone(), "localhost".into(), "127.0.0.1".into()],
    )?;
    let (cert, pin) = verify_and_sign_server_csr(&csr, &ca, &meta, 365)?;
    phone_mcp_core::pqc::build_server_tls_config(
        &fs::read(&paths.ca_cert_path)?,
        cert.as_bytes(),
        key.as_bytes(),
    )?;
    let pending = paths.pki_dir.join(format!("server-{pin}.key"));
    write_secret_file(&pending, key.as_bytes())?;
    write_secret_file(&paths.server_cert_path, cert.as_bytes())?;
    fs::rename(pending, &paths.server_key_path)?;
    Ok(())
}

pub async fn local_command(
    paths: &ModePaths,
    mode: phone_mcp_core::types::RuntimeMode,
    args: &[&str],
    data: &[u8],
) -> Result<Vec<u8>> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let executable = std::env::current_exe()?;
    // The x86 Android test harness runs libtest, which cannot parse CLI
    // subcommands. Use the actual daemon installed alongside that fixture.
    #[cfg(all(test, target_arch = "x86_64", target_env = "musl"))]
    let executable = match crate::android::CHAT_GUEST_BIN.get() {
        Some(dir) if dir == &paths.bin_dir => dir.join("phone-mcpd"),
        _ => executable,
    };
    let mut child = tokio::process::Command::new(executable)
        .args(["--mode", &mode.to_string(), "--data-dir"])
        .arg(&paths.data_dir)
        .arg("authority")
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let out = tokio::time::timeout(std::time::Duration::from_secs(4), async move {
        let mut stdin = child.stdin.take().context("missing stdin")?;
        stdin.write_all(data).await?;
        drop(stdin);
        child
            .wait_with_output()
            .await
            .context("local administration failed")
    })
    .await??;
    ensure!(out.status.success(), "AGENT_DECISION_FAILED");
    Ok(out.stdout)
}

fn init(paths: &ModePaths) -> Result<()> {
    ensure!(
        fs::read_dir(&paths.pki_dir)?.next().is_none(),
        "PKI already initialized"
    );
    let ca = generate_root_ca("Phone-MCP local ML-DSA-87 CA", 1825)?;
    let (server_key, csr) = generate_server_key_and_csr(
        DEFAULT_SERVER_NAME,
        &[
            DEFAULT_SERVER_NAME.into(),
            "localhost".into(),
            "127.0.0.1".into(),
        ],
    )?;
    let (server_cert, _) = verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 365)?;
    write_secret_file(
        &paths.pki_dir.join("authority.key"),
        ca.ca_key_pem.as_bytes(),
    )?;
    write_secret_file(
        &paths.pki_dir.join("authority.json"),
        &serde_json::to_vec(&ca.ca_meta)?,
    )?;
    write_secret_file(&paths.ca_cert_path, ca.ca_cert_pem.as_bytes())?;
    write_secret_file(&paths.server_key_path, server_key.as_bytes())?;
    write_secret_file(&paths.server_cert_path, server_cert.as_bytes())?;
    AllowedClients::default().save(&paths.allowed_clients_path)?;
    Ok(())
}

fn input(limit: usize) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    std::io::stdin()
        .take(limit as u64 + 1)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() <= limit, "input too large");
    Ok(raw)
}

fn checked_request(name: &str, digest: &str, raw: &[u8]) -> Result<AgentRequest> {
    validate_name(name)?;
    ensure!(
        raw.len() <= MAX_REQUEST_BYTES && parse_sha384_hex(digest)? == sha384(raw),
        "unexpected request digest or size"
    );
    let request: AgentRequest = serde_json::from_slice(raw)?;
    ensure!(request.name == name, "agent name mismatch");
    Ok(request)
}

fn pending_path(paths: &ModePaths, name: &str) -> Result<std::path::PathBuf> {
    validate_name(name)?;
    Ok(paths.pki_dir.join("pending").join(format!("{name}.json")))
}

fn grant_path(paths: &ModePaths, pin: &str) -> Result<std::path::PathBuf> {
    parse_sha384_hex(pin)?;
    Ok(paths.pki_dir.join("grants").join(format!("{pin}.json")))
}

fn submit(paths: &ModePaths, name: &str, digest: &str, raw: &[u8]) -> Result<()> {
    checked_request(name, digest, raw)?;
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        !clients.clients.iter().any(|c| c.label == name),
        "agent name already in use"
    );
    let file = pending_path(paths, name)?;
    if file.try_exists()? {
        ensure!(
            fs::read(file)? == raw,
            "a different request is pending for this name"
        );
        return Ok(());
    }
    write_secret_file(&file, raw)
}

fn active<'a>(
    clients: &'a AllowedClients,
    name: &str,
    role: ClientRole,
) -> Result<&'a AllowedClientEntry> {
    clients
        .clients
        .iter()
        .find(|c| c.label == name && c.role == role)
        .context("unknown agent")
}

fn leaf_pin(pem: &str) -> Result<String> {
    Ok(sha384_hex(load_certs_pem(pem.as_bytes())?[0].as_ref()))
}

fn collect(paths: &ModePaths, name: &str, digest: &str) -> Result<AgentGrant> {
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let act = active(&clients, name, ClientRole::Act)?;
    let ro = active(&clients, name, ClientRole::Readonly)?;
    let mut grant: AgentGrant =
        serde_json::from_slice(&fs::read(grant_path(paths, &act.sha384)?)?)?;
    ensure!(
        act.is_current()
            && grant.name == name
            && grant.request_sha384 == digest
            && leaf_pin(&grant.act_cert_pem)? == act.sha384
            && leaf_pin(&grant.readonly_cert_pem)? == ro.sha384,
        "grant is no longer current"
    );
    grant.server_cert_sha384 = server_pin(paths)?;
    Ok(grant)
}

fn decide(
    paths: &ModePaths,
    name: &str,
    digest: &str,
    action: Decision,
    approval: AgentApproval,
) -> Result<()> {
    let file = pending_path(paths, name)?;
    match action {
        Decision::Revoke => {
            let clients = AllowedClients::load(&paths.allowed_clients_path)?;
            ensure!(
                active(&clients, name, ClientRole::Act)?.sha384 == digest,
                "agent has changed"
            );
            revoke(paths, name)
        }
        Decision::Approve => approve(paths, name, digest, &fs::read(file)?, approval).map(|_| ()),
        Decision::Reject => {
            ensure!(
                sha384_hex(&fs::read(&file)?) == digest,
                "request has changed"
            );
            fs::remove_file(file)?;
            Ok(())
        }
    }
}

fn pending_requests(paths: &ModePaths, clients: &AllowedClients) -> Result<Vec<serde_json::Value>> {
    let mut pending = vec![];
    let dir = paths.pki_dir.join("pending");
    if dir.try_exists()? {
        for file in fs::read_dir(dir)? {
            let path = file?.path();
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if validate_name(name).is_err() || clients.clients.iter().any(|c| c.label == name) {
                continue;
            }
            let Ok(raw) = fs::read(path.as_path()) else {
                continue;
            };
            pending.push(serde_json::json!({"name":name,"sha384":sha384_hex(&raw)}));
        }
    }
    pending.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(pending)
}

#[cfg(target_os = "linux")]
pub(crate) fn pairing_pending(paths: &ModePaths) -> Result<bool> {
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    Ok(!pending_requests(paths, &clients)?.is_empty())
}

/// Metadata only. No certificate, key, or arbitrary request text reaches the WebView.
pub fn inventory(paths: &ModePaths) -> Result<(serde_json::Value, AllowedClients)> {
    ensure!(
        paths.pki_dir.join("authority.json").is_file(),
        "phone authority required"
    );
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let mut agents = vec![];
    for entry in clients.clients.iter().filter(|c| c.role == ClientRole::Act) {
        agents.push(serde_json::json!({"name":entry.label, "sha384":entry.sha384, "expires_at":entry.expires_at,"policy":entry.policy}));
    }
    let pending = pending_requests(paths, &clients)?;
    let server_expiry = certificate_expiry(&fs::read(&paths.server_cert_path)?)?;
    Ok((
        serde_json::json!({"managed": true, "pending":pending, "agents":agents,"server_expires_at":server_expiry,"server_sha384":server_pin(paths)?}),
        clients,
    ))
}

fn approve(
    paths: &ModePaths,
    name: &str,
    digest: &str,
    raw: &[u8],
    approval: AgentApproval,
) -> Result<AgentGrant> {
    let request = checked_request(name, digest, raw)?;
    let clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        !clients.clients.iter().any(|c| c.label == name),
        "agent name already in use"
    );
    let file = pending_path(paths, name)?;
    if file.try_exists()? {
        ensure!(fs::read(&file)? == raw, "different pending request");
    }
    let policy = if approval == AgentApproval::Disabled {
        IdentityPolicy {
            approval: AgentApproval::ReadOnly,
            display_access: Some(phone_mcp_core::config::DisplayAccess::Off),
            packages: Some(vec![]),
            acknowledge: Some(false),
            permissions: Some(phone_mcp_core::permissions::Permissions::closed()),
            ..Default::default()
        }
    } else {
        IdentityPolicy {
            approval,
            ..Default::default()
        }
    };
    policy.validate()?;
    let grant = issue(paths, request, raw, clients, None, policy)?;
    let _ = fs::remove_file(file);
    Ok(grant)
}

fn renew(paths: &ModePaths, renewal: RenewalRequest) -> Result<AgentGrant> {
    let raw = renewal.request.as_bytes();
    ensure!(raw.len() <= MAX_REQUEST_BYTES, "request too large");
    let request: AgentRequest = serde_json::from_slice(raw)?;
    validate_name(&request.name)?;
    // A regular (including remote) renewal always looks up the signed name.
    let name = request.name.clone();
    replace_pair(
        paths,
        &name,
        request,
        raw,
        &renewal.readonly_cert_pem,
        &renewal.act_cert_pem,
    )
}

fn rename(
    paths: &ModePaths,
    name: &str,
    new_name: &str,
    pin: &str,
    digest: &str,
    raw: &[u8],
) -> Result<AgentGrant> {
    validate_name(name)?;
    let request = checked_request(new_name, digest, raw)?;
    ensure!(name != new_name, "identity name unchanged");
    ensure!(
        !pending_path(paths, new_name)?.try_exists()?,
        "name has a pending request"
    );
    let current: AgentGrant = serde_json::from_slice(&fs::read(grant_path(paths, pin)?)?)?;
    ensure!(
        current.name == name && leaf_pin(&current.act_cert_pem)? == pin,
        "identity has changed"
    );
    replace_pair(
        paths,
        name,
        request,
        raw,
        &current.readonly_cert_pem,
        &current.act_cert_pem,
    )
}

fn replace_pair(
    paths: &ModePaths,
    name: &str,
    request: AgentRequest,
    raw: &[u8],
    readonly_cert: &str,
    act_cert: &str,
) -> Result<AgentGrant> {
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        request.name == name || !clients.clients.iter().any(|c| c.label == request.name),
        "identity name already in use"
    );
    let act = active(&clients, name, ClientRole::Act)?;
    let ro = active(&clients, name, ClientRole::Readonly)?;
    ensure!(
        act.is_current()
            && ro.is_current()
            && leaf_pin(act_cert)? == act.sha384
            && leaf_pin(readonly_cert)? == ro.sha384,
        "renewal requires the current pair of certificates"
    );
    for (csr, pem) in [(&request.act, act_cert), (&request.readonly, readonly_cert)] {
        ensure!(
            certificate_expiry(pem.as_bytes())? > crate::state::now_epoch_ms() / 1000,
            "expired agent must be enrolled again"
        );
        ensure!(
            csr.matches_leaf_key(pem.as_bytes())?,
            "renewal cannot change keys"
        );
    }
    let scope = act.scope().to_owned();
    let policy = act.policy.clone();
    let old = grant_path(paths, &act.sha384)?;
    clients.clients.retain(|c| c.label != name);
    let grant = issue(paths, request, raw, clients, Some(scope), policy)?;
    let _ = fs::remove_file(old);
    Ok(grant)
}

fn issue(
    paths: &ModePaths,
    request: AgentRequest,
    raw: &[u8],
    mut clients: AllowedClients,
    enrollment_id: Option<String>,
    policy: IdentityPolicy,
) -> Result<AgentGrant> {
    let name = &request.name;
    let key = Zeroizing::new(fs::read_to_string(paths.pki_dir.join("authority.key"))?);
    let meta: CaMetadata =
        serde_json::from_slice(&fs::read(paths.pki_dir.join("authority.json"))?)?;
    let (readonly_cert_pem, ro_pin) = approve_client_csr(
        &request.readonly,
        name,
        ClientRole::Readonly,
        &key,
        &meta,
        30,
    )?;
    let (act_cert_pem, act_pin) =
        approve_client_csr(&request.act, name, ClientRole::Act, &key, &meta, 30)?;
    let server_cert = load_certs_pem(&fs::read(&paths.server_cert_path)?)?;
    let config = DaemonConfig::load_or_default(&paths.config_path)?;
    let addr: std::net::SocketAddr = config.listen_addr.parse()?;
    let grant = AgentGrant {
        name: name.to_owned(),
        request_sha384: sha384_hex(raw),
        ca_cert_pem: fs::read_to_string(&paths.ca_cert_path)?,
        server_name: config.server_name,
        server_cert_sha384: sha384_hex(server_cert[0].as_ref()),
        port: addr.port(),
        readonly_cert_pem,
        act_cert_pem,
    };
    let expires_at = Some(
        certificate_expiry(grant.act_cert_pem.as_bytes())?
            .min(certificate_expiry(grant.readonly_cert_pem.as_bytes())?),
    );
    // Save the public result first. Collect only serves the pin in the atomic allowlist.
    write_secret_file(&grant_path(paths, &act_pin)?, &serde_json::to_vec(&grant)?)?;
    clients.add_pair(name, &ro_pin, &act_pin, policy, enrollment_id, expires_at);
    clients.save(&paths.allowed_clients_path)?;
    Ok(grant)
}

fn revoke(paths: &ModePaths, name: &str) -> Result<()> {
    validate_name(name)?;
    let mut clients = AllowedClients::load(&paths.allowed_clients_path)?;
    let old = grant_path(paths, &active(&clients, name, ClientRole::Act)?.sha384)?;
    let scope = active(&clients, name, ClientRole::Act)?.scope().to_owned();
    clients.app_catalog.assignments.remove(&scope);
    let before = clients.clients.len();
    clients.clients.retain(|c| c.label != name);
    ensure!(clients.clients.len() < before, "unknown agent");
    clients.save(&paths.allowed_clients_path)?;
    let _ = fs::remove_file(old);
    let _ = fs::remove_file(pending_path(paths, name)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use phone_mcp_core::{pqc::generate_client_csr, types::RuntimeMode};

    #[test]
    fn pki_lock_ends_with_the_guard_even_if_a_descriptor_survives() {
        let root = tempfile::tempdir().unwrap();
        let open = || fs::File::open(root.path()).unwrap();
        let first = open();
        let second = open();
        let lock = PkiLock::acquire(&first).unwrap();
        // A clone keeps the same open file description as a forked child.
        let inherited = first.try_clone().unwrap();
        assert!(matches!(
            PkiLock::acquire(&second),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(lock);
        drop(first);
        let next = PkiLock::acquire(&second).unwrap();
        drop(inherited);
        assert!(matches!(
            open().try_lock(),
            Err(fs::TryLockError::WouldBlock)
        ));
        drop(next);
        open().try_lock().unwrap();
    }

    #[test]
    fn phone_issues_distinct_scoped_pairs_and_revokes_by_name() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(tmp.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        assert!(init(&paths).is_err());
        let server = fs::read(&paths.server_cert_path).unwrap();
        for name in ["alpha", "beta"] {
            let mut req = AgentRequest {
                name: name.into(),
                readonly: generate_client_csr(name, ClientRole::Readonly).unwrap().1,
                act: generate_client_csr(name, ClientRole::Act).unwrap().1,
            };
            let bytes = serde_json::to_vec(&req).unwrap();
            let pin = sha384_hex(&bytes);
            assert!(approve(&paths, "other", &pin, &bytes, AgentApproval::Client).is_err());
            assert!(approve(&paths, name, &"0".repeat(96), &bytes, AgentApproval::Client).is_err());
            req.act.role = ClientRole::Readonly;
            let wrong = serde_json::to_vec(&req).unwrap();
            assert!(
                approve(
                    &paths,
                    name,
                    &sha384_hex(&wrong),
                    &wrong,
                    AgentApproval::Client
                )
                .is_err()
            );
            let grant = approve(&paths, name, &pin, &bytes, AgentApproval::Client).unwrap();
            assert!(
                !serde_json::to_string(&grant)
                    .unwrap()
                    .contains("PRIVATE KEY")
            );
            assert!(approve(&paths, name, &pin, &bytes, AgentApproval::Client).is_err());
        }
        let list = AllowedClients::load(&paths.allowed_clients_path)
            .unwrap()
            .clients;
        assert_eq!(list.len(), 4);
        assert_eq!(list[0].act_pin, list[1].act_pin);
        assert_ne!(list[0].act_pin, list[2].act_pin);
        revoke(&paths, "alpha").unwrap();
        assert_eq!(
            AllowedClients::load(&paths.allowed_clients_path)
                .unwrap()
                .clients,
            &list[2..]
        );
        assert_eq!(server, fs::read(&paths.server_cert_path).unwrap());
    }

    fn public_request(name: &str) -> String {
        serde_json::to_string(&AgentRequest {
            name: name.to_owned(),
            readonly: generate_client_csr(name, ClientRole::Readonly).unwrap().1,
            act: generate_client_csr(name, ClientRole::Act).unwrap().1,
        })
        .unwrap()
    }

    #[test]
    fn manager_pair_only_persists_a_closed_policy_on_both_roles() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(tmp.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        for name in ["implicit", "explicit"] {
            let request = public_request(name);
            let digest = sha384_hex(request.as_bytes());
            submit(&paths, name, &digest, request.as_bytes()).unwrap();
            let mut payload = serde_json::json!({"name":name,"sha384":digest,"action":"approve"});
            if name == "explicit" {
                payload["approval"] = "disabled".into();
            }
            let choice: LocalDecision = serde_json::from_value(payload).unwrap();
            assert_eq!(choice.approval, AgentApproval::Disabled);
            decide(&paths, name, &digest, choice.action, choice.approval).unwrap();
            collect(&paths, name, &digest).unwrap();
        }
        let clients = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        assert_eq!(clients.clients.len(), 4);
        for client in clients.clients {
            let p = client.policy;
            assert_eq!(p.display(), phone_mcp_core::config::DisplayAccess::Off);
            assert_eq!(
                p.viewer_access(),
                phone_mcp_core::config::DisplayAccess::Off
            );
            assert!(!p.can_control() && !p.can_ack() && p.shared_threads.is_empty());
            assert!(!p.auto_renew && !p.allows("org.example.calculator"));
        }
    }

    #[test]
    fn inventory_counts_connections_by_paired_identity_and_role_until_disconnect() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(tmp.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        let enroll = |name: &str| {
            let request = public_request(name);
            let grant = approve(
                &paths,
                name,
                &sha384_hex(request.as_bytes()),
                request.as_bytes(),
                AgentApproval::Phone,
            )
            .unwrap();
            leaf_pin(&grant.act_cert_pem).unwrap()
        };
        let alpha = enroll("alpha");
        let beta = enroll("beta");
        let owner = crate::state::DaemonState::new(
            RuntimeMode::Root,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([42; 32]),
            vec![],
        )
        .unwrap();
        let a = owner.for_identity(Some(alpha));
        let b = owner.for_identity(Some(beta));
        let status = |name: &str| {
            let report = owner.identity_inventory(&Default::default()).unwrap();
            let row = report["agents"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["name"] == name)
                .unwrap();
            (
                row["online"].as_bool().unwrap(),
                row["lan_connected"].as_bool().unwrap(),
                row["connections"]["readonly"].as_u64().unwrap(),
                row["connections"]["act"].as_u64().unwrap(),
            )
        };
        assert_eq!(status("alpha"), (false, false, 0, 0));
        let local = a.session_open(ClientRole::Readonly, false);
        let first = a.session_open(ClientRole::Act, true);
        let second = a.session_open(ClientRole::Act, true);
        let other = b.session_open(ClientRole::Readonly, true);
        assert_eq!(status("alpha"), (true, true, 1, 2));
        drop(first);
        assert_eq!(status("alpha"), (true, true, 1, 1));
        drop(second);
        assert_eq!(status("alpha"), (true, false, 1, 0));
        assert_eq!(status("beta"), (true, true, 1, 0));
        drop((local, other));
        assert_eq!(status("alpha"), (false, false, 0, 0));
        assert_eq!(status("beta"), (false, false, 0, 0));
    }

    #[test]
    fn server_rotation_keeps_ca_and_policy_changes_bind_both_leaves() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        let name = "laptop";
        let req = public_request(name);
        let digest = sha384_hex(req.as_bytes());
        let grant = approve(&paths, name, &digest, req.as_bytes(), AgentApproval::Client).unwrap();
        let act = leaf_pin(&grant.act_cert_pem).unwrap();
        let policy = IdentityPolicy {
            approval: AgentApproval::AllowedApps,
            packages: Some(vec!["org.example.chat".into()]),
            auto_renew: true,
            shared_threads: vec![format!("g_{}", "01".repeat(16))],
            ..Default::default()
        };
        assert!(update_policy(&paths, name, &"00".repeat(48), policy.clone()).is_err());
        assert!(
            update_policy(
                &paths,
                name,
                &act,
                IdentityPolicy {
                    approval: AgentApproval::Client,
                    packages: Some(vec!["*".into()]),
                    auto_renew: true,
                    shared_threads: vec![],
                    ..Default::default()
                }
            )
            .is_err()
        );
        update_policy(&paths, name, &act, policy.clone()).unwrap();
        let prior = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        for c in &prior.clients {
            assert_eq!(
                c.policy,
                IdentityPolicy {
                    revision: Some(1),
                    ..policy.clone()
                }
            );
            assert!(c.policy.allows("org.example.chat"));
            assert!(!c.policy.allows("org.example.chat.other"));
        }
        let pin = server_pin(&paths).unwrap();
        rotate_server(&paths, &pin).unwrap();
        assert!(rotate_server(&paths, &pin).is_err());
        let new = collect(&paths, name, &digest).unwrap();
        assert_ne!(pin, new.server_cert_sha384);
        assert_eq!(grant.ca_cert_pem, new.ca_cert_pem);
        assert_eq!(
            AllowedClients::load(&paths.allowed_clients_path).unwrap(),
            prior
        );
        let renewal = || RenewalRequest {
            request: req.clone(),
            readonly_cert_pem: grant.readonly_cert_pem.clone(),
            act_cert_pem: grant.act_cert_pem.clone(),
        };
        assert!(renew_due(&paths, &act, renewal()).is_err());
        let mut due = prior;
        for c in &mut due.clients {
            c.expires_at = Some(crate::state::now_epoch_ms() / 1000 + 120);
        }
        due.save(&paths.allowed_clients_path).unwrap();
        update_policy(&paths, name, &act, IdentityPolicy::default()).unwrap();
        assert!(renew_due(&paths, &act, renewal()).is_err());
        update_policy(&paths, name, &act, policy.clone()).unwrap();
        renew_due(&paths, &act, renewal()).unwrap();
        assert!(renew_due(&paths, &act, renewal()).is_err());
        assert!(
            AllowedClients::load(&paths.allowed_clients_path)
                .unwrap()
                .clients
                .iter()
                .all(|c| c.policy
                    == IdentityPolicy {
                        revision: Some(3),
                        ..policy.clone()
                    }
                    && c.scope() == act.as_str())
        );
    }

    #[test]
    fn owner_review_is_bound_to_the_current_public_request_and_grant() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        assert!(inventory(&paths).is_err());
        init(&paths).unwrap();
        let name = "desktop";
        let first = public_request(name);
        let second = public_request(name);
        let old = sha384_hex(first.as_bytes());
        let digest = sha384_hex(second.as_bytes());
        submit(&paths, name, &old, first.as_bytes()).unwrap();
        assert!(submit(&paths, name, &digest, second.as_bytes()).is_err());
        assert!(collect(&paths, name, &old).is_err());
        decide(&paths, name, &old, Decision::Reject, AgentApproval::Client).unwrap();
        submit(&paths, name, &digest, second.as_bytes()).unwrap();
        assert!(decide(&paths, name, &old, Decision::Approve, AgentApproval::Client).is_err());
        assert!(decide(&paths, name, &old, Decision::Reject, AgentApproval::Client).is_err());
        let (view, _) = inventory(&paths).unwrap();
        assert_eq!(view["pending"][0]["sha384"], digest);
        assert!(!view.to_string().contains("public_key"));
        decide(
            &paths,
            name,
            &digest,
            Decision::Approve,
            AgentApproval::Client,
        )
        .unwrap();
        assert!(
            decide(
                &paths,
                name,
                &digest,
                Decision::Approve,
                AgentApproval::Client
            )
            .is_err()
        );
        assert!(collect(&paths, name, &old).is_err());
        let grant = collect(&paths, name, &digest).unwrap();
        let pin = leaf_pin(&grant.act_cert_pem).unwrap();
        let (view, _) = inventory(&paths).unwrap();
        assert_eq!(view["pending"], serde_json::json!([]));
        assert_eq!(view["agents"][0]["sha384"], pin);
        assert!(view["agents"][0]["expires_at"].is_number());
        assert!(!view.to_string().contains("CERTIFICATE"));
        decide(&paths, name, &pin, Decision::Revoke, AgentApproval::Client).unwrap();
        assert!(collect(&paths, name, &digest).is_err());
        approve(&paths, name, &old, first.as_bytes(), AgentApproval::Client).unwrap();
        assert!(decide(&paths, name, &pin, Decision::Revoke, AgentApproval::Client).is_err());
        assert!(pending_path(&paths, "../bad").is_err());
    }

    #[test]
    fn only_the_local_owner_can_rename_a_current_same_key_pair() {
        use phone_mcp_core::pqc::ClientCsr;

        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        let (ro, _) = generate_client_csr("before", ClientRole::Readonly).unwrap();
        let (act, _) = generate_client_csr("before", ClientRole::Act).unwrap();
        let signed = |name: &str| {
            serde_json::to_vec(&AgentRequest {
                name: name.into(),
                readonly: ClientCsr::for_existing_key(name, ClientRole::Readonly, &ro).unwrap(),
                act: ClientCsr::for_existing_key(name, ClientRole::Act, &act).unwrap(),
            })
            .unwrap()
        };
        let original = signed("before");
        let old = approve(
            &paths,
            "before",
            &sha384_hex(&original),
            &original,
            AgentApproval::Disabled,
        )
        .unwrap();
        let pin = leaf_pin(&old.act_cert_pem).unwrap();
        let pending = public_request("reserved");
        submit(
            &paths,
            "reserved",
            &sha384_hex(pending.as_bytes()),
            pending.as_bytes(),
        )
        .unwrap();
        let other = public_request("taken");
        approve(
            &paths,
            "taken",
            &sha384_hex(other.as_bytes()),
            other.as_bytes(),
            AgentApproval::Client,
        )
        .unwrap();

        // Application references belong to the enrollment even though every
        // owner edit and TLS request must still use the current leaf.
        use crate::app_policies::manage;
        use phone_mcp_core::permissions::{AppRules, Rule};
        use serde_json::json;
        let rev = manage(&paths, json!({"op":"list"})).unwrap()["revision"].clone();
        let assignment = json!({"op":"create","sha384":pin,"title":"Office",
            "apps":{"org.example.calc":AppRules::uniform(Rule::Session)}});
        let plan = manage(
            &paths,
            json!({"op":"preview","revision":rev,"change":assignment}),
        )
        .unwrap();
        manage(
            &paths,
            json!({"op":"commit","revision":rev,"change":assignment,"review":plan["review"]}),
        )
        .unwrap();
        let proposal = signed("after");
        let digest = sha384_hex(&proposal);
        let renewal = |grant: &AgentGrant| RenewalRequest {
            request: String::from_utf8(proposal.clone()).unwrap(),
            act_cert_pem: grant.act_cert_pem.clone(),
            readonly_cert_pem: grant.readonly_cert_pem.clone(),
        };
        let before = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        let change = |new_name: &str, raw: &[u8]| {
            rename(&paths, "before", new_name, &pin, &sha384_hex(raw), raw)
        };
        assert!(renew(&paths, renewal(&old)).is_err());
        for name in ["before", "reserved", "taken"] {
            assert!(change(name, &signed(name)).is_err());
        }
        assert!(change("different", &proposal).is_err());
        assert!(change("after", public_request("after").as_bytes()).is_err());
        assert!(rename(&paths, "before", "after", &pin, &pin, &proposal).is_err());
        assert!(rename(&paths, "before", "after", &digest, &digest, &proposal).is_err());
        assert_eq!(
            AllowedClients::load(&paths.allowed_clients_path).unwrap(),
            before
        );

        let renamed = change("after", &proposal).unwrap();
        assert!(change("after", &proposal).is_err());
        assert!(collect(&paths, "before", &old.request_sha384).is_err());
        assert_eq!(
            collect(&paths, "after", &digest).unwrap().act_cert_pem,
            renamed.act_cert_pem
        );
        assert!(renew(&paths, renewal(&old)).is_err());
        let current = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        for role in [ClientRole::Act, ClientRole::Readonly] {
            let first = active(&before, "before", role).unwrap();
            let second = active(&current, "after", role).unwrap();
            assert!(
                current
                    .find_by_sha384(&parse_sha384_hex(&first.sha384).unwrap())
                    .is_none()
            );
            assert_eq!(second.scope(), first.scope());
            assert_eq!(second.policy, first.policy);
            assert_eq!(
                active(&before, "taken", role).unwrap(),
                active(&current, "taken", role).unwrap()
            );
        }
        let renewed = renew(&paths, renewal(&renamed)).unwrap();
        assert_eq!(renewed.name, "after");
        assert_ne!(renewed.act_cert_pem, renamed.act_cert_pem);
        let after = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        assert_eq!(after.app_catalog, before.app_catalog);
        assert!(after.app_catalog.assignments.contains_key(&pin));
        let fresh = manage(&paths, json!({"op":"list"})).unwrap();
        assert!(
            manage(
                &paths,
                json!({"op":"preview","revision":fresh["revision"],
            "change":{"op":"assign","sha384":pin,"policies":[],"paused":false}})
            )
            .is_err()
        );
        revoke(&paths, "after").unwrap();
        let unlinked = AllowedClients::load(&paths.allowed_clients_path)
            .unwrap()
            .app_catalog;
        assert!(unlinked.assignments.is_empty());
        assert_eq!(unlinked.policies, before.app_catalog.policies);
    }

    #[test]
    fn renewal_keeps_display_scope_but_retires_both_old_pins() {
        let dir = tempfile::tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Root, Some(dir.path()));
        paths.ensure_dirs().unwrap();
        init(&paths).unwrap();
        let name = "desktop";
        let original = public_request(name);
        let digest = sha384_hex(original.as_bytes());
        let grant = approve(
            &paths,
            name,
            &digest,
            original.as_bytes(),
            AgentApproval::Client,
        )
        .unwrap();
        let old_act = leaf_pin(&grant.act_cert_pem).unwrap();
        let old_ro = leaf_pin(&grant.readonly_cert_pem).unwrap();
        let make = |request: String, pair: &AgentGrant| RenewalRequest {
            request,
            act_cert_pem: pair.act_cert_pem.clone(),
            readonly_cert_pem: pair.readonly_cert_pem.clone(),
        };
        assert!(renew(&paths, make(public_request(name), &grant)).is_err());
        // Profiles issued before expiry metadata existed must remain upgradable.
        let mut before = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        for c in &mut before.clients {
            c.expires_at = None;
        }
        before.save(&paths.allowed_clients_path).unwrap();
        let fresh = renew(&paths, make(original.clone(), &grant)).unwrap();
        assert!(renew(&paths, make(original.clone(), &grant)).is_err());
        assert!(
            decide(
                &paths,
                name,
                &old_act,
                Decision::Revoke,
                AgentApproval::Client
            )
            .is_err()
        );
        let clients = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        for old in [&old_act, &old_ro] {
            assert!(
                clients
                    .find_by_sha384(&parse_sha384_hex(old).unwrap())
                    .is_none()
            );
        }
        assert_eq!(fresh.server_cert_sha384, grant.server_cert_sha384);
        let again = renew(&paths, make(original.clone(), &fresh)).unwrap();
        let mut clients = AllowedClients::load(&paths.allowed_clients_path).unwrap();
        for c in &clients.clients {
            assert_eq!(c.scope(), old_act.as_str());
            assert!(c.is_current());
            assert!(!phone_mcp_core::enrollment::renewal_due(
                c.expires_at.unwrap()
            ));
        }
        assert!(phone_mcp_core::enrollment::renewal_due(
            crate::state::now_epoch_ms() / 1000 + 86_400
        ));
        clients.clients[0].enrollment_id = None;
        clients.save(&paths.allowed_clients_path).unwrap();
        assert!(AllowedClients::load(&paths.allowed_clients_path).is_err());
        for c in &mut clients.clients {
            c.enrollment_id = Some(old_act.clone());
            c.expires_at = Some(1);
        }
        clients.save(&paths.allowed_clients_path).unwrap();
        assert!(renew(&paths, make(original.clone(), &again)).is_err());
        assert!(
            clients
                .find_by_sha384(&parse_sha384_hex(&clients.clients[0].sha384).unwrap())
                .is_none()
        );
        revoke(&paths, name).unwrap();
        assert!(renew(&paths, make(original, &again)).is_err());
    }
}
