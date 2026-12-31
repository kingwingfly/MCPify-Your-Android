//! Linux desktop Gateway. Each listener fixes the profile, client UID and
//! role before accepting input. Only transport and viewer state are shared.
mod config;
pub(crate) use config::editor::configure;
pub(crate) mod control;
pub(crate) mod lan;
mod observe;
pub(crate) use observe::verify_forward;
mod renewal;
mod subscription;
pub(crate) mod viewer;

use crate::{
    ClientRole, NativePreviewManager, PqcMtlsClient, PreviewMode, build_preview_manager,
    run_session, run_with_signals,
};
use anyhow::{Context, Result, ensure};
use config::Profile;
use phone_mcp_core::client_config::{ClientConfig, ClientFormat, StdioServer};
use phone_mcp_core::desktop;
use phone_mcp_core::types::{BindingId, SubscriptionName};
use std::{
    io::{self, BufRead, Read, Write},
    net::Shutdown,
    os::linux::net::SocketAddrExt,
    os::unix::net::{SocketAddr, UnixListener as StdListener, UnixStream as StdStream},
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{OnceCell, Semaphore},
    task::JoinSet,
};
use tracing::{info, warn};

#[derive(Clone, Debug)]
enum Preference {
    Id(BindingId),
    Name(SubscriptionName),
}

impl std::str::FromStr for Preference {
    type Err = &'static str;
    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.starts_with("b:") {
            value.parse().map(Self::Id)
        } else {
            value.parse().map(Self::Name)
        }
    }
}

#[derive(Debug, clap::Args)]
pub(crate) struct Serve {
    /// Owner's private gateway.toml. Profile paths are relative to this file.
    #[arg(long)]
    config: PathBuf,
    /// Force automatic preview off for all routes. The owner can still open a viewer.
    #[arg(long, conflicts_with = "preview")]
    headless: bool,
    /// Force automatic preview on for all Act routes. Otherwise use each route’s setting.
    #[arg(long)]
    preview: bool,
    /// Check profiles and permissions without binding listeners or connecting.
    #[arg(long, conflicts_with = "print_for")]
    check: bool,
    /// Verify the attached phone over pinned mTLS and save USB preference for one ADB route.
    #[arg(long, value_name = "ROUTE", conflicts_with_all = ["check", "print_for", "headless", "preview"])]
    prefer_usb: Option<String>,
    /// Print MCP client configuration only for this Linux UID and exit.
    #[arg(long, value_name = "UID")]
    print_for: Option<u32>,
    #[arg(long, visible_alias = "format", requires = "print_for", help = ClientFormat::HELP)]
    client: Option<ClientFormat>,
    /// Limit the exported endpoints to this route for the selected UID.
    #[arg(long, requires = "print_for")]
    route: Option<String>,
    /// Resolve a current binding name on the live Gateway, or pass its stable b:… ID offline.
    #[arg(long, requires = "route", value_name = "NAME_OR_ID")]
    default_subscription: Option<Preference>,
    /// Ask the Agent to confirm each successfully summarized batch through Act.
    #[arg(long, requires = "default_subscription")]
    ack_after_summary: bool,
}

#[derive(Debug, clap::Args)]
pub(crate) struct Connect {
    /// Desktop Gateway owner's Linux UID. Defaults to this account.
    #[arg(long, default_value_t = owner_uid())]
    owner_uid: u32,
    /// Public route name, never a file path or device address.
    #[arg(long)]
    route: String,
    #[arg(long, default_value = "readonly")]
    endpoint: ClientRole,
    /// Stable binding ID from Gateway export. Old name-only defaults require a fresh export.
    #[arg(long, value_name = "BINDING_ID")]
    default_subscription: Option<Preference>,
    /// Ask the Agent to confirm completed batches. Does not grant Act access.
    #[arg(long, requires = "default_subscription")]
    ack_after_summary: bool,
}

fn owner_uid() -> u32 {
    unsafe { libc::geteuid() }
}

fn address(owner: u32, uid: u32, name: &str, role: ClientRole) -> Result<SocketAddr> {
    ensure!(
        owner != 0 && uid != 0 && config::valid_name(name),
        "invalid route or UID"
    );
    let label = format!("io.local.phonemcp.v2.{owner}.{uid}.{name}.{role}");
    Ok(SocketAddr::from_abstract_name(label.as_bytes())?)
}

fn client_config(routes: &[Profile], uid: u32) -> Result<ClientConfig> {
    let exe = std::env::current_exe()?
        .into_os_string()
        .into_string()
        .map_err(|_| anyhow::anyhow!("MCP requires a UTF-8 executable path"))?;
    let owner = owner_uid().to_string();
    let mut config = ClientConfig::default();
    for route in routes.iter().filter(|r| r.uid == uid) {
        for role in route.endpoints() {
            config.servers.insert(
                format!("phone-{}-{role}", route.name),
                StdioServer {
                    command: exe.clone(),
                    args: vec![
                        "connect".into(),
                        "--owner-uid".into(),
                        owner.clone(),
                        "--route".into(),
                        route.name.clone(),
                        "--endpoint".into(),
                        role.to_string(),
                    ],
                },
            );
        }
    }
    ensure!(!config.servers.is_empty(), "no routes for this UID");
    Ok(config)
}

// Flush each chunk, including the final newline of a multi-buffer MCP reply.
// Generic pipe-to-socket copies can hold a partial line until the next call.
fn relay(mut from: impl Read, mut to: impl Write) -> io::Result<()> {
    let mut buf = [0; 16384];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                to.write_all(&buf[..n])?;
                to.flush()?;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

// Negotiate at the client-facing stdio boundary, including for a desktop
// Gateway that predates the discovery probe. With preferences we also track
// metadata request IDs. The forwarded requests always remain byte-identical.
fn forward_input(
    mut input: impl BufRead,
    mut socket: impl Write,
    mut output: impl Write,
    hints: Option<&subscription::Hints>,
) -> io::Result<()> {
    let mut line = Vec::new();
    loop {
        line.clear();
        input
            .by_ref()
            .take((crate::MAX_LINE + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if line.is_empty() {
            return Ok(());
        }
        if line.len() > crate::MAX_LINE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let request = serde_json::from_slice(&line).ok();
        if let Some(reply) = request.as_ref().and_then(crate::discovery_reply) {
            writeln!(output, "{reply}")?;
            output.flush()?;
        } else {
            if let (Some(hints), Some(request)) = (hints, request.as_ref()) {
                hints.observe(request);
            }
            socket.write_all(&line)?;
            socket.flush()?;
        }
        if hints.is_none() {
            return relay(input, socket);
        }
    }
}

// A blocking stdin read must not keep the connector alive after the Gateway
// exits. The input thread owns only this socket and no credentials.
pub(crate) fn connect(args: Connect) -> Result<()> {
    let addr = address(args.owner_uid, owner_uid(), &args.route, args.endpoint)?;
    let socket = StdStream::connect_addr(&addr)
        .context("route unavailable, check desktop Gateway and UID")?;
    socket.set_nonblocking(true)?;
    let socket = UnixStream::from_std(socket)?;
    ensure!(
        socket.peer_cred()?.uid() == args.owner_uid,
        "unexpected desktop account"
    );
    let socket = socket.into_std()?;
    socket.set_nonblocking(false)?;
    let mut writer = socket.try_clone()?;
    // Local first line, consumed before MCP. A preference never changes ACLs,
    // the role, the caller UID or the bytes of any forwarded tool request.
    if let Some(Preference::Id(id)) = &args.default_subscription {
        writeln!(writer, "{}{}", control::PREFERENCE_PREFIX, id.as_str())?;
    }
    let hints = args.default_subscription.map(|name| {
        Arc::new(match name {
            Preference::Id(id) => {
                subscription::Hints::new(&args.route, &id, args.ack_after_summary)
            }
            Preference::Name(_) => subscription::Hints::outdated(),
        })
    });
    let requests = hints.clone();
    std::thread::spawn(move || {
        let _ = forward_input(
            io::stdin().lock(),
            &writer,
            io::stdout(),
            requests.as_deref(),
        );
        let _ = writer.shutdown(Shutdown::Write);
    });
    if let Some(hints) = hints {
        hints.forward(io::BufReader::new(socket), io::stdout())?;
    } else {
        relay(socket, io::stdout())?;
    }
    Ok(())
}

pub(crate) struct Route {
    profile: Profile,
    preview_override: Option<bool>,
    auto_preview: Arc<AtomicBool>,
    preview: OnceCell<Option<Arc<NativePreviewManager>>>,
    slots: Arc<Semaphore>,
    renewal: renewal::Schedule,
    control: Arc<control::Control>,
}

impl Route {
    async fn viewer(
        self: &Arc<Self>,
        client: &Arc<PqcMtlsClient>,
    ) -> Option<Arc<NativePreviewManager>> {
        self.preview
            .get_or_init(|| async {
                let manager = build_preview_manager(
                    client,
                    ClientRole::Act,
                    &self.profile.path,
                    PreviewMode::Native,
                    false,
                )?;
                manager.attach_gateway(
                    self.auto_preview.clone(),
                    self.profile.targets.subscribe(),
                    Arc::downgrade(self),
                );
                Some(manager)
            })
            .await
            .clone()
    }

    async fn session(self: &Arc<Self>, socket: UnixStream, role: ClientRole) -> Result<()> {
        let profile = &self.profile;
        // Keep a read lease until this session ends. A renewal replaces both
        // leaves and would otherwise retire a live connection on the phone.
        let _lease = self.renewal.open(self).await;
        let mut client = PqcMtlsClient::new(profile.config.clone(), role, false)?;
        client.forward = profile.forward.clone();
        client.discovery = profile.discovery.clone();
        client.targets = Some(profile.targets.clone());
        let client = Arc::new(client);
        // Attach on Act even when the route switch is initially off so existing
        // sessions see owner changes. Never open an ADB forward just for a viewer.
        let preview = if role.allows_act() && self.preview_override != Some(false) {
            self.viewer(&client).await
        } else {
            None
        };
        let session = self.control.register(role, Arc::downgrade(&client));
        let (reader, writer) = socket.into_split();
        run_session(reader, writer, client, preview, Some(&session)).await
    }

    async fn listen(self: Arc<Self>, listener: UnixListener, role: ClientRole) -> Result<()> {
        let mut clients = JoinSet::new();
        loop {
            tokio::select! {
                Some(_) = clients.join_next() => {}
                accepted = listener.accept() => {
                    let (stream, _) = accepted?;
                    if !stream.peer_cred().is_ok_and(|p| p.uid() == self.profile.uid) {
                        continue;
                    }
                    let Ok(slot) = self.slots.clone().try_acquire_owned() else { continue };
                    let Some(stop) = self.control.token() else {continue};
                    let route = self.clone();
                    clients.spawn(async move {
                        let _slot = slot;
                        tokio::select! {
                            biased;
                            _ = stop.cancelled() => {}
                            result = route.session(stream,role) => if result.is_err() {
                                warn!(route = %route.profile.name, %role, "MCP connection ended with an error");
                            }
                        }
                    });
                }
            }
        }
    }

    // A viewer can outlive the last MCP process. Repair its route on loss
    // without requiring a panel refresh or submitting a viewer action.
    pub(crate) async fn recover_viewer(&self) {
        let Some(stop) = self.control.token() else {
            return;
        };
        let Ok(_lease) = self.renewal.try_read() else {
            return;
        };
        tokio::select! {
            _ = stop.cancelled() => {},
            _ = tokio::time::timeout(std::time::Duration::from_secs(18),
                observe::verify_route(&self.profile)) => {},
        }
    }

    async fn shutdown(&self) {
        if let Some(Some(viewer)) = self.preview.get() {
            viewer.shutdown_all().await;
        }
        if let Some(forward) = &self.profile.forward
            && forward.close().await.is_err()
        {
            warn!(route = %self.profile.name, "could not remove ADB forward");
        }
    }
}

pub(crate) async fn serve(args: Serve) -> Result<()> {
    if let Some(name) = args.prefer_usb {
        config::editor::prefer_usb(&args.config, &name).await?;
        println!("Phone verified. Restart the Gateway to prefer USB with wireless ADB fallback.");
        return Ok(());
    }
    let mut profiles = config::load(&args.config)?;
    if let Some(uid) = args.print_for {
        if let Some(route) = &args.route {
            profiles.retain(|profile| &profile.name == route);
        }
        let config = client_config(&profiles, uid)?;
        let binding = match args.default_subscription {
            None => None,
            Some(Preference::Id(id)) => Some(id),
            Some(Preference::Name(name)) => {
                let route = args.route.context("select a route")?;
                Some(control::resolve_binding(&args.config, route, uid, &name).await?)
            }
        };
        println!(
            "{}",
            config
                .render_gateway(
                    args.client.unwrap_or_default(),
                    binding.as_ref(),
                    args.ack_after_summary
                )?
                .trim_end()
        );
        return Ok(());
    }
    if args.check {
        println!("{} routes validated offline", profiles.len());
        return Ok(());
    }

    // Fail startup as a unit. No partial set of routes is served on collision.
    let mut sockets = Vec::new();
    let mut routes = Vec::new();
    let panel_address = desktop::address(owner_uid(), &args.config)?;
    let panel_listener =
        StdListener::bind_addr(&panel_address).context("desktop control socket already in use")?;
    panel_listener.set_nonblocking(true)?;
    let panel_listener = UnixListener::from_std(panel_listener)?;
    for profile in profiles {
        let paused = profile.path.with_file_name("desktop-paused").try_exists()?;
        let preview_override = (args.preview || args.headless).then_some(args.preview);
        let auto_preview =
            profile.access.allows_act() && preview_override.unwrap_or(profile.auto_preview);
        let route = Arc::new(Route {
            profile,
            preview_override,
            auto_preview: Arc::new(AtomicBool::new(auto_preview)),
            preview: OnceCell::new(),
            slots: Arc::new(Semaphore::new(8)),
            renewal: renewal::Schedule::default(),
            control: Arc::new(control::Control::new(paused)),
        });
        for role in route.profile.endpoints() {
            let addr = address(owner_uid(), route.profile.uid, &route.profile.name, role)?;
            let listener = StdListener::bind_addr(&addr).context("route already in use")?;
            listener.set_nonblocking(true)?;
            sockets.push((route.clone(), UnixListener::from_std(listener)?, role));
        }
        routes.push(route);
    }
    for route in &routes {
        route.profile.bind_uid(true)?;
    }
    let mut tasks = JoinSet::new();
    tasks.spawn(control::serve(panel_listener, routes.clone()));
    for route in &routes {
        if route.profile.auto_renew {
            let route = route.clone();
            tasks.spawn(async move { route.renewal.run(&route).await });
        }
    }
    for (route, socket, role) in sockets {
        tasks.spawn(route.listen(socket, role));
    }
    info!(routes = routes.len(), "desktop MCP Gateway ready");
    let result =
        run_with_signals(async { tasks.join_next().await.context("no listeners")?? }).await;
    tasks.shutdown().await;
    for route in routes {
        route.shutdown().await;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stdio_discovery_negotiates_sessions_without_swallowing_initialize() {
        let probe = r#"{"jsonrpc":"2.0","id":"probe","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28"}}}"#;
        let init = "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"initialize\"}\n";
        for (input, fallback) in [
            (format!("{probe}\n{init}"), true),
            (init.to_string(), false),
        ] {
            let mut socket = Vec::new();
            let mut output = Vec::new();
            forward_input(input.as_bytes(), &mut socket, &mut output, None).unwrap();
            assert_eq!(socket, init.as_bytes());
            if fallback {
                let v: serde_json::Value = serde_json::from_slice(&output).unwrap();
                assert_eq!(v["id"], "probe");
                assert_eq!(v["error"]["code"], -32601);
            } else {
                assert!(output.is_empty());
            }
        }
    }

    #[test]
    fn route_names_cannot_alias_another_endpoint() {
        for name in [
            "",
            "a.b",
            "a/b",
            "hello world",
            "abc-",
            "-test",
            "x\n",
            &"a".repeat(33),
        ] {
            assert!(!config::valid_name(name));
        }
        assert!(config::valid_name("desk-2"));
        let base = address(1, 2, "work", ClientRole::Readonly).unwrap();
        for other in [
            address(1, 2, "work", ClientRole::Act),
            address(2, 1, "work", ClientRole::Readonly),
            address(1, 3, "work", ClientRole::Readonly),
            address(1, 2, "home", ClientRole::Readonly),
        ] {
            assert_ne!(base.as_abstract_name(), other.unwrap().as_abstract_name());
        }
    }

    #[tokio::test]
    async fn connector_rejects_impostor_before_forwarding_bytes() {
        // Simulate an unrelated user claiming the expected socket name first.
        let uid = owner_uid();
        if uid == 0 {
            return;
        }
        let fake_owner = uid + 1;
        let route = format!("test-{}", std::process::id());
        let endpoint = ClientRole::Readonly;
        let path = address(fake_owner, uid, &route, endpoint).unwrap();
        let listener = StdListener::bind_addr(&path).unwrap();
        let error = connect(Connect {
            owner_uid: fake_owner,
            route,
            endpoint,
            default_subscription: None,
            ack_after_summary: false,
        })
        .unwrap_err();
        assert!(error.to_string().contains("unexpected desktop account"));
        let mut peer = listener.accept().unwrap().0;
        assert_eq!(peer.read(&mut [0u8; 1]).unwrap(), 0);
    }

    #[test]
    fn relay_flushes_large_lines_and_fragmented_newlines() {
        let mut source = vec![b'x'; 16 * 1024 * 2];
        source.push(b'\n');
        let mut dest = Vec::new();
        relay(source.as_slice(), &mut dest).unwrap();
        assert_eq!(source, dest);
    }
}
