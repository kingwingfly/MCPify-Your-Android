//! Run a disposable daemon and the real CLI on loopback with a one-day
//! enrollment. The test never needs ADB, a phone or any existing profile.
use anyhow::{Result, ensure};
use phone_mcp_core::{
    config::{AllowedClientEntry, AllowedClients, DEFAULT_SERVER_NAME, IdentityPolicy, ModePaths},
    enrollment::{AgentGrant, AgentRequest, certificate_expiry, renewal_due},
    pqc::{approve_client_csr, load_certs_pem, sha384_hex, write_secret_file},
    types::{ClientRole, RuntimeMode},
};
use std::{
    fs,
    net::TcpListener,
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use zeroize::Zeroizing;

#[tokio::test]
#[ignore = "requires the Linux release phone-mcp-ctl"]
async fn owner_opt_in_controls_signed_renewal() -> Result<()> {
    run_renewal(false).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires a non-root account and the Linux release Gateway and CLI"]
async fn gateway_renews_an_idle_readonly_route_without_exporting_act() -> Result<()> {
    run_renewal(true).await
}

// In scripts/test-lan.py only, relay encrypted bytes from the disposable
// private link to the loopback daemon. The Gateway must discover the address,
// pass it privately to the CLI, and leave the saved profile untouched.
#[cfg(target_os = "linux")]
async fn advertise_renewal_target(profile: &Path, target: std::net::SocketAddr) -> Result<()> {
    use phone_mcp_core::{config::ProxyConfig, lan};
    use std::os::unix::fs::MetadataExt;
    let parent = std::env::var("PRISM_TEST_PARENT_NET")?;
    ensure!(parent != fs::metadata("/proc/self/ns/net")?.ino().to_string());
    let addr = std::net::SocketAddrV4::new("10.96.40.3".parse()?, target.port());
    let incoming = tokio::net::TcpListener::bind(addr).await?;
    let announcements = lan::sender(addr)?;
    let mut config = ProxyConfig::load(profile)?;
    config.target_addr = "127.0.0.1:1".into();
    config.save(profile)?;
    tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_millis(125));
        loop {
            tokio::select! {
                _ = timer.tick() => { let _ = announcements.send_to(lan::ANNOUNCEMENT,lan::GROUP); }
                result = incoming.accept() => {
                    let Ok((mut client, _)) = result else {break};
                    tokio::spawn(async move {
                        if let Ok(mut daemon) = tokio::net::TcpStream::connect(target).await {
                            let _ = tokio::io::copy_bidirectional(&mut client, &mut daemon).await;
                        }
                    });
                }
            }
        }
    });
    Ok(())
}

async fn run_renewal(gateway: bool) -> Result<()> {
    let dir = tempfile::tempdir()?;
    let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(&dir.path().join("phone")));
    let pki = dir.path().join("desktop/pki");
    let ctl = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/release/phone-mcp-ctl");
    let client = |args: &[&str]| {
        Command::new(&ctl)
            .arg("--pki-dir")
            .arg(&pki)
            .arg("agent")
            .args(args)
            .output()
    };
    let daemon = || {
        let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_phone-mcpd"));
        cmd.args(["--mode", "shell", "--data-dir"])
            .arg(&paths.data_dir)
            .kill_on_drop(true);
        cmd
    };
    ensure!(
        daemon()
            .args(["authority", "init"])
            .status()
            .await?
            .success()
    );
    let name = "office";
    ensure!(client(&["request", "--name", name])?.status.success());
    let request = fs::read(pki.join("request.json"))?;
    let req: AgentRequest = serde_json::from_slice(&request)?;
    let meta = serde_json::from_slice(&fs::read(paths.pki_dir.join("authority.json"))?)?;
    let key = Zeroizing::new(fs::read_to_string(paths.pki_dir.join("authority.key"))?);
    let (act_cert_pem, act) = approve_client_csr(&req.act, name, ClientRole::Act, &key, &meta, 1)?;
    let (readonly_cert_pem, read) =
        approve_client_csr(&req.readonly, name, ClientRole::Readonly, &key, &meta, 1)?;
    drop(key);
    let expires_at = Some(
        certificate_expiry(act_cert_pem.as_bytes())?
            .min(certificate_expiry(readonly_cert_pem.as_bytes())?),
    );
    let mut allowed = AllowedClients::default();
    for (role, sha384) in [(ClientRole::Act, act.clone()), (ClientRole::Readonly, read)] {
        allowed.clients.push(AllowedClientEntry {
            act_pin: act.clone(),
            enrollment_id: None,
            label: name.into(),
            role,
            sha384,
            expires_at,
            policy: IdentityPolicy {
                approval: Default::default(),
                packages: Some(vec!["org.example.chat".into()]),
                auto_renew: false,
                shared_threads: vec![],
                ..Default::default()
            },
        });
    }
    allowed.save(&paths.allowed_clients_path)?;
    let socket = TcpListener::bind("127.0.0.1:0")?;
    let addr = socket.local_addr()?;
    fs::write(&paths.config_path, format!("listen_addr = \"{addr}\"\n"))?;
    let grant = serde_json::to_vec(&AgentGrant {
        name: name.into(),
        request_sha384: sha384_hex(&request),
        server_name: DEFAULT_SERVER_NAME.into(),
        server_cert_sha384: sha384_hex(
            load_certs_pem(&fs::read(&paths.server_cert_path)?)?[0].as_ref(),
        ),
        port: addr.port(),
        ca_cert_pem: fs::read_to_string(&paths.ca_cert_path)?,
        readonly_cert_pem,
        act_cert_pem,
    })?;
    let bundle = dir.path().join("grant.json");
    fs::write(&bundle, &grant)?;
    ensure!(
        client(&[
            "install",
            "--grant",
            bundle.to_str().unwrap(),
            "--sha384",
            &sha384_hex(&grant)
        ])?
        .status
        .success()
    );
    let cert = pki.join("client-act-cert.pem");
    let old = fs::read(&cert)?;
    let readonly = pki.join("client-readonly-cert.pem");
    let old_readonly = fs::read(&readonly)?;
    let pending = pki.join("renewal.pending");
    drop(socket);
    let mut srv = daemon().arg("serve").stdout(Stdio::null()).spawn()?;
    tokio::time::timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect(addr).await.is_err() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?;
    let refused = client(&["sync"])?;
    ensure!(
        !refused.status.success()
            && String::from_utf8_lossy(&refused.stderr).contains("phone denied renewal")
    );
    ensure!(old == fs::read(&cert)? && !pending.exists());
    for entry in &mut allowed.clients {
        entry.policy.auto_renew = true;
    }
    allowed.save(&paths.allowed_clients_path)?;
    // Simulate losing the previous POST result. No retry, even across a restart.
    write_secret_file(&pending, b"unknown")?;
    let held = client(&["sync"])?;
    ensure!(
        !held.status.success() && String::from_utf8_lossy(&held.stderr).contains("outcome unknown")
    );
    ensure!(fs::read(&cert)? == old);
    fs::remove_file(&pending)?;
    let profile = pki.with_file_name("proxy.toml");
    if gateway {
        let cfg = dir.path().join("gateway.toml");
        let route = format!("renew-{}", std::process::id());
        #[cfg(target_os = "linux")]
        let discover = std::env::var_os("PRISM_TEST_PARENT_NET").is_some();
        #[cfg(not(target_os = "linux"))]
        let discover = false;
        #[cfg(target_os = "linux")]
        if discover {
            advertise_renewal_target(&profile, addr).await?;
        }
        let previous = fs::read(&profile)?;
        let toml = format!(
            "[[route]]\nname = \"{route}\"\nprofile = \"desktop/proxy.toml\"\ntransport = \"direct\"\nauto_renew = true\nlan_discovery = {discover}\n"
        );
        write_secret_file(&cfg, toml.as_bytes())?;
        let mut command = tokio::process::Command::new(ctl.with_file_name("phone-mcp-proxy"));
        command
            .args(["gateway", "--config"])
            .arg(&cfg)
            .kill_on_drop(true);
        let uid = std::os::unix::fs::MetadataExt::uid(&fs::metadata(&cfg)?);
        let exports = Command::new(ctl.with_file_name("phone-mcp-proxy"))
            .args(["gateway", "--config"])
            .arg(&cfg)
            .args(["--print-for", &uid.to_string()])
            .output()?;
        ensure!(exports.status.success());
        let exported: serde_json::Value = serde_json::from_slice(&exports.stdout)?;
        let routes = exported["mcpServers"].as_object().unwrap();
        ensure!(routes.len() == 1 && routes.contains_key(&format!("phone-{route}-readonly")));
        ensure!(fs::read(&cert)? == old && !pki.with_file_name("desktop-client.uid").exists());
        let mut gateway = command.arg("--headless").spawn()?;
        tokio::time::timeout(Duration::from_secs(10), async {
            while fs::read(&cert)? == old || pending.exists() {
                ensure!(gateway.try_wait()?.is_none(), "Gateway quit before renewal");
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        gateway.kill().await?;
        ensure!(previous == fs::read(&profile)?);
    } else {
        // The forwarded endpoint must apply to this call only.
        let mut cfg = phone_mcp_core::config::ProxyConfig::load(&profile)?;
        cfg.target_addr = "127.0.0.1:1".into();
        cfg.save(&profile)?;
        let previous = fs::read(&profile)?;
        ensure!(
            client(&["sync", "--forwarded-port", &addr.port().to_string()])?
                .status
                .success()
        );
        ensure!(fs::read(&profile)? == previous);
    }
    ensure!(!pending.exists() && old_readonly != fs::read(readonly)?);
    let new = fs::read(&cert)?;
    ensure!(new != old && !renewal_due(certificate_expiry(&new)?));
    let current = AllowedClients::load(&paths.allowed_clients_path)?;
    ensure!(
        current.clients.len() == 2
            && current
                .clients
                .iter()
                .all(|e| e.scope() == act.as_str() && e.policy == allowed.clients[0].policy)
    );
    ensure!(client(&["sync"])?.status.success() && new == fs::read(&cert)?);
    srv.kill().await?;
    Ok(())
}
