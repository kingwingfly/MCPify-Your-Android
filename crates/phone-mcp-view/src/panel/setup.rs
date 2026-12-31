//! Configuration and pairing run outside the live Gateway so the panel can
//! set up a first device. Local ADB discovery lists existing transports only.
use anyhow::{Context, Result, ensure};
use crossbeam_channel::{Receiver, Sender, bounded};
use phone_mcp_core::desktop::{
    ConnectedClient, MAX_REPLY, Request, SetupReply, SetupRequest, SubscriptionList,
};
use std::{
    fs,
    io::Read,
    net::{Ipv4Addr, SocketAddrV4},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::Command,
    sync::{mpsc, oneshot},
    time::timeout,
};
use zeroize::Zeroizing;

pub enum Job {
    Devices(oneshot::Sender<super::devices::Inventory>),
    Configure(SetupRequest),
    Clients {
        route: String,
        client_uid: u32,
        reply: oneshot::Sender<Vec<ConnectedClient>>,
    },
    Subscriptions {
        route: String,
        client_uid: u32,
        reply: oneshot::Sender<SubscriptionList>,
    },
    SubmitAdb {
        name: String,
        serial: String,
    },
    CollectAdb {
        name: String,
        serial: String,
        digest: Option<String>,
    },
    Pair {
        name: String,
        ip: Ipv4Addr,
        confirmation: oneshot::Receiver<String>,
    },
    Restart,
}

pub enum Update {
    Config(Option<SetupReply>),
    Submitted(Option<AdbRequest>),
    Collected(Option<String>),
    Invitation {
        endpoint: SocketAddrV4,
        digest: String,
        svg: Zeroizing<Vec<u8>>,
    },
    Confirm,
    Paired(bool),
    Restarted(bool),
}

pub enum AdbStatus {
    Approved,
    TimedOut,
    Interrupted,
}

pub struct AdbRequest {
    pub name: String,
    pub digest: String,
    pub approval: oneshot::Receiver<AdbStatus>,
}

pub struct Setup {
    pub jobs: mpsc::Sender<Job>,
    pub updates: Receiver<Update>,
    pub default_config: bool,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        // Do not leave a QR listener or a file behind when the window is closed.
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Setup {
    pub fn start(config: PathBuf) -> Result<Self> {
        let cfg = std::path::absolute(config)?;
        let default_config = super::backend::config_path().is_ok_and(|p| p == cfg);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (jobs, mut queue) = mpsc::channel(1);
        let (out, updates) = bounded(4);
        let (stop, stopped) = oneshot::channel();
        let thread =
            std::thread::Builder::new()
                .name("prism-setup".into())
                .spawn(move || {
                    runtime.block_on(async move {
                    let work = async {
                        while let Some(job) = queue.recv().await {
                            let update = match job {
                                Job::Devices(reply) => {
                                    tokio::spawn(super::devices::scan(reply));
                                    continue;
                                }
                                Job::Clients { route, client_uid, mut reply } => {
                                    let path = cfg.clone();
                                    tokio::spawn(async move {
                                        let lookup = super::backend::exchange::<Vec<ConnectedClient>>(
                                            &path, Request::Clients { route, client_uid }
                                        );
                                        tokio::select! {
                                            _ = reply.closed() => {}
                                            result = timeout(Duration::from_secs(3), lookup) => {
                                                if let Ok(Ok(list)) = result && list.len() <= 8 {
                                                    let _ = reply.send(list);
                                                }
                                            }
                                        }
                                    });
                                    continue;
                                }
                                Job::Subscriptions { route, client_uid, mut reply } => {
                                    let path = cfg.clone();
                                    tokio::spawn(async move {
                                        let lookup = super::backend::exchange::<SubscriptionList>(
                                            &path, Request::Subscriptions { route, client_uid }
                                        );
                                        tokio::select! {
                                            _ = reply.closed() => {}
                                            result = timeout(Duration::from_secs(9), lookup) => {
                                                if let Ok(Ok(list)) = result && list.valid() {
                                                    let _ = reply.send(list);
                                                }
                                            }
                                        }
                                    });
                                    continue;
                                }
                                Job::Configure(req) => Update::Config(
                                    timeout(Duration::from_secs(15), configure(&cfg, req))
                                        .await
                                        .ok()
                                        .and_then(Result::ok),
                                ),
                                Job::Restart => {
                                    Update::Restarted(default_config && restart().await)
                                }
                                Job::SubmitAdb { name, serial } => Update::Submitted(
                                    timeout(Duration::from_secs(40), submit_adb(&cfg, name, serial))
                                        .await.ok().and_then(Result::ok),
                                ),
                                Job::CollectAdb { name, serial, digest } => Update::Collected(
                                    timeout(Duration::from_secs(40), adb_command(&cfg, &name, &serial, AdbCommand::Collect(digest.as_deref())))
                                        .await.ok().and_then(Result::ok).map(|_| name),
                                ),
                                Job::Pair {
                                    name,
                                    ip,
                                    confirmation,
                                } => Update::Paired(
                                    pair(&cfg, &name, ip, confirmation, &out).await.is_ok(),
                                ),
                            };
                            if out.try_send(update).is_err() {
                                break;
                            }
                        }
                    };
                    tokio::select! { _ = stopped => {}, _ = work => {} }
                });
                })?;
        jobs.try_send(Job::Configure(SetupRequest::List))
            .map_err(|_| anyhow::anyhow!("configuration worker unavailable"))?;
        Ok(Self {
            jobs,
            updates,
            default_config,
            stop: Some(stop),
            thread: Some(thread),
        })
    }
}

fn sibling(program: &str) -> Result<Command> {
    ensure!(unsafe { libc::geteuid() } != 0, "run as desktop owner");
    let mut child = Command::new(std::env::current_exe()?.with_file_name(program));
    child
        .kill_on_drop(true)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    Ok(child)
}

async fn configure(config: &Path, request: SetupRequest) -> Result<SetupReply> {
    let mut child = sibling("phone-mcp-proxy")?
        .args(["configure", "--config"])
        .arg(config)
        .spawn()?;
    let mut line = serde_json::to_vec(&request)?;
    line.push(b'\n');
    child
        .stdin
        .take()
        .context("stdin")?
        .write_all(&line)
        .await?;
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .context("stdout")?
        .take((MAX_REPLY + 1) as u64)
        .read_to_end(&mut bytes)
        .await?;
    ensure!(
        bytes.len() <= MAX_REPLY && child.wait().await?.success(),
        "configuration unavailable"
    );
    Ok(serde_json::from_slice(&bytes)?)
}

async fn restart() -> bool {
    timeout(
        Duration::from_secs(20),
        Command::new("/usr/bin/systemctl")
            .args(["--user", "restart", "phone-mcp-gateway.service"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .is_ok_and(|s| s.is_ok_and(|s| s.success()))
}

pub fn valid_name(name: &str) -> bool {
    phone_mcp_core::enrollment::validate_name(name).is_ok()
}

fn pki(cfg: &Path, name: &str) -> Result<PathBuf> {
    ensure!(valid_name(name), "invalid identity name");
    let mut dir = cfg.parent().context("configuration directory")?.to_owned();
    // A pairing may create credentials even when no Gateway is running.
    // Never follow a redirected path below the owner's configuration root.
    for component in ["", "agents", name, "pki"] {
        if !component.is_empty() {
            dir.push(component);
        }
        match fs::symlink_metadata(&dir) {
            Ok(meta) => ensure!(
                meta.is_dir()
                    && meta.uid() == unsafe { libc::geteuid() }
                    && meta.mode() & 0o022 == 0,
                "untrusted pairing directory"
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(dir)
}

enum AdbCommand<'a> {
    Submit,
    Check(&'a str),
    Collect(Option<&'a str>),
}

async fn adb_command(
    cfg: &Path,
    name: &str,
    serial: &str,
    command: AdbCommand<'_>,
) -> Result<String> {
    let mut ctl = sibling("phone-mcp-ctl")?;
    ctl.arg("--pki-dir")
        .arg(pki(cfg, name)?)
        .args(["agent", "pair-usb", "--name", name, "--serial", serial])
        .stdin(Stdio::null());
    if matches!(command, AdbCommand::Collect(_)) {
        ctl.arg("--collect");
    }
    if let AdbCommand::Check(digest) | AdbCommand::Collect(Some(digest)) = command {
        ctl.args(["--check", digest]);
    }
    let mut child = ctl.spawn()?;
    let mut line = String::new();
    child
        .stdout
        .take()
        .context("stdout")?
        .take(512)
        .read_to_string(&mut line)
        .await?;
    ensure!(child.wait().await?.success(), "ADB pairing unavailable");
    Ok(line)
}

async fn wait_for_approval(cfg: &Path, name: &str, serial: &str, digest: &str) -> Result<()> {
    loop {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let line = adb_command(cfg, name, serial, AdbCommand::Check(digest)).await?;
        match line.trim_end() {
            "APPROVED" => return Ok(()),
            "UNAVAILABLE" => continue,
            _ => anyhow::bail!("unexpected approval response"),
        }
    }
}

async fn submit_adb(cfg: &Path, name: String, serial: String) -> Result<AdbRequest> {
    let line = adb_command(cfg, &name, &serial, AdbCommand::Submit).await?;
    let digest = line
        .trim_end()
        .strip_prefix("READY ")
        .context("invalid response")?;
    ensure!(
        digest.len() == 96 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
        "invalid request digest"
    );
    // Only the page that owns this receiver can start installation. Leaving
    // it cancels the read-only checks, even when the next page reuses the name.
    let (mut tx, approval) = oneshot::channel();
    let submitted = AdbRequest {
        name: name.clone(),
        digest: digest.to_owned(),
        approval,
    };
    let path = cfg.to_owned();
    let expected = digest.to_owned();
    tokio::spawn(async move {
        let check = wait_for_approval(&path, &name, &serial, &expected);
        tokio::select! {
            _ = tx.closed() => {}
            result = timeout(Duration::from_secs(120), check) => {
                let _ = tx.send(match result {
                    Ok(Ok(())) => AdbStatus::Approved,
                    Err(_) => AdbStatus::TimedOut,
                    Ok(Err(_)) => AdbStatus::Interrupted,
                });
            }
        }
    });
    Ok(submitted)
}

pub fn profile(name: &str) -> String {
    format!("agents/{name}/proxy.toml")
}

fn ready(line: &str, ip: Ipv4Addr) -> Result<(String, SocketAddrV4)> {
    let (digest, endpoint) = line
        .strip_prefix("READY ")
        .and_then(|s| s.split_once(' '))
        .context("unexpected response")?;
    let endpoint = endpoint.parse::<SocketAddrV4>()?;
    ensure!(
        digest.len() == 96
            && digest.bytes().all(|c| c.is_ascii_hexdigit())
            && *endpoint.ip() == ip
            && endpoint.port() >= 1024,
        "invalid invitation"
    );
    Ok((digest.to_owned(), endpoint))
}

fn load_svg(path: &Path) -> Result<Zeroizing<Vec<u8>>> {
    let mut bytes = Zeroizing::new(Vec::new());
    let max = 512 * 1024;
    fs::File::open(path)?
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= max as usize && bytes.starts_with(b"<svg ") && bytes.ends_with(b"</svg>"),
        "invalid QR image"
    );
    Ok(bytes)
}

async fn pair(
    cfg: &Path,
    name: &str,
    ip: Ipv4Addr,
    mut confirmation: oneshot::Receiver<String>,
    out: &Sender<Update>,
) -> Result<()> {
    ensure!(
        valid_name(name) && ip.is_private(),
        "invalid pairing parameters"
    );
    let pki = pki(cfg, name)?;
    let tmp = tempfile::Builder::new()
        .prefix("prism-pair-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let svg = tmp.path().join("invite.svg");
    let mut child = sibling("phone-mcp-ctl")?
        .arg("--pki-dir")
        .arg(&pki)
        .args([
            "agent",
            "pair",
            "--panel",
            "--name",
            name,
            "--listen",
            &format!("{ip}:0"),
            "--svg",
        ])
        .arg(&svg)
        .spawn()?;
    let mut messages = BufReader::new(child.stdout.take().context("stdout")?.take(512)).lines();
    let invitation = async {
        let line = messages
            .next_line()
            .await?
            .context("could not start pairing")?;
        let (digest, endpoint) = ready(&line, ip)?;
        let svg = load_svg(&svg)?;
        tmp.close()?;
        out.try_send(Update::Invitation {
            endpoint,
            digest,
            svg,
        })
        .map_err(|_| anyhow::anyhow!("panel closed"))?;
        ensure!(
            messages.next_line().await?.as_deref() == Some("CONFIRM"),
            "no grant"
        );
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        _ = &mut confirmation => anyhow::bail!("pairing cancelled"),
        result = timeout(Duration::from_secs(180),invitation) => result??,
    }
    out.try_send(Update::Confirm)
        .map_err(|_| anyhow::anyhow!("panel closed"))?;
    // The owner supplies these digits independently, from the phone.
    let mut prefix = timeout(Duration::from_secs(120), confirmation).await??;
    ensure!(valid_prefix(&prefix), "expected 16 hex digits");
    prefix.push('\n');
    child
        .stdin
        .take()
        .context("stdin")?
        .write_all(prefix.as_bytes())
        .await?;
    ensure!(
        timeout(Duration::from_secs(15), child.wait())
            .await??
            .success(),
        "pairing failed"
    );
    Ok(())
}

pub fn valid_prefix(text: &str) -> bool {
    text.len() == 16 && text.bytes().all(|x| x.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_valid_agent_names_form_paths() {
        for invalid in [
            "",
            "A",
            ".",
            "../test",
            "bad\n",
            "/tmp",
            "x-",
            "1a",
            "a\\b",
            &"a".repeat(33),
        ] {
            assert!(!valid_name(invalid));
        }
        assert!(valid_name("office-2"));
        assert_eq!(profile("office-2"), "agents/office-2/proxy.toml");
        assert!(valid_prefix("0123456789abcdef"));
        assert!(!valid_prefix("0123456789abcdef\n"));
    }

    #[test]
    fn only_accept_expected_invitation_metadata() {
        let address = Ipv4Addr::new(192, 168, 1, 2);
        let prefix = format!("READY {} ", "a".repeat(96));
        assert!(ready(&format!("{prefix}{address}:45678"), address).is_ok());
        assert!(ready(&format!("{prefix}127.0.0.1:45678"), address).is_err());
        assert!(ready(&format!("{prefix}{address}:0"), address).is_err());
        assert!(ready("READY arbitrary text", address).is_err());
    }

    #[test]
    fn pairing_stays_in_an_owner_controlled_profile() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let config = dir.path().join("gateway.toml");
        assert_eq!(
            pki(&config, "demo").unwrap(),
            dir.path().join("agents/demo/pki")
        );
        assert!(pki(&config, "../bad").is_err());
        std::os::unix::fs::symlink(dir.path(), dir.path().join("agents")).unwrap();
        assert!(pki(&config, "demo").is_err());
    }
}
