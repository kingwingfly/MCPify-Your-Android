mod act_auth;
mod actuation;
mod android;
mod authority;
mod bridge_ipc;
mod gate;
mod image_som;
mod lan;
mod mcp_act;
mod mcp_readonly;
mod pairing;
mod peer_cert;
mod screen_tree;
mod state;
mod storage;
mod sys_unix;
mod ui_action;
mod ui_query;
mod vd_internal;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Body;
use base64::Engine as _;
use clap::{Parser, Subcommand};
use http::{Request, StatusCode};
use hyper::body::Incoming;
use hyper_util::{
    rt::{TokioExecutor, TokioIo},
    server::conn::auto::Builder as AutoServerBuilder,
    service::TowerToHyperService,
};
use phone_mcp_core::config::{AllowedClients, DaemonConfig, ModePaths, RulesFile};
use phone_mcp_core::pqc::{
    build_server_tls_config, extract_server_session_auth, generate_server_key_and_csr, hex_decode,
    hex_encode, random_bytes, wrap_master_key_mlkem1024, write_secret_file,
};
use phone_mcp_core::types::{PeerRole, RuntimeMode, TlsSessionAuth};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tower::Service;
use zeroize::Zeroizing;

use crate::act_auth::ActAuthGuard;
use crate::android::AndroidBridge;
use crate::mcp_act::ActMcpServer;
use crate::mcp_readonly::ReadonlyMcpServer;
#[cfg(test)]
use crate::state::now_epoch_ms;
use crate::state::{DaemonState, VdCloseReason};

#[derive(Debug, Parser)]
#[command(
    name = "phone-mcpd",
    about = "Standalone PQC-secured Android Phone MCP Daemon"
)]
struct Cli {
    /// Execution mode: "root" (default, /data/adb/phone_mcpd) or "shell" (non-root UID 2000, /data/local/tmp/phone_mcpd).
    #[arg(long, default_value = "root", global = true)]
    mode: RuntimeMode,

    /// Optional data directory override.
    #[arg(long, global = true)]
    data_dir: Option<PathBuf>,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Inspect an installed root peer. Pin only the signer of an explicitly approved APK file.
    PeerCert {
        #[arg(long)]
        peer: PeerRole,
        /// SHA-384 of the trusted APK file itself.
        #[arg(long)]
        apk_sha384: Option<String>,
        /// Authorize rotation by supplying the previously approved signer SHA-384.
        #[arg(long, requires = "apk_sha384")]
        replace: Option<String>,
    },
    /// Manage the phone-local authority offline. No signing operations are exposed over MCP.
    Authority {
        #[command(subcommand)]
        operation: authority::Operation,
    },
    /// Generate on-device ML-DSA-87 server private key (0600) and print signed ServerCsr JSON to stdout.
    InitCsr {
        /// Server Common Name / primary SAN.
        #[arg(long, default_value = "cas.phone-mcp.internal")]
        cn: String,
        /// Additional SANs (defaults include cn, localhost, 127.0.0.1).
        #[arg(long = "san")]
        sans: Vec<String>,
    },
    /// Import 32-byte (64-hex or base64) noroot IPC secret from stdin or device clipboard into <data_dir>/noroot[_vdhost]_ipc.secret (0600).
    ImportNorootKey {
        /// Target IPC peer: "bridge" (default), "capture" or "vdhost".
        #[arg(long, default_value = "bridge")]
        peer: PeerRole,
        /// Read the 32-byte pairing secret from Android clipboard via ShellHelper and immediately clear clipboard after saving.
        #[arg(long, default_value_t = false)]
        from_clipboard: bool,
        /// Import directly from the shell-only Display or Capture provider. Never print its secret.
        #[arg(long, conflicts_with = "from_clipboard")]
        from_provider: bool,
    },
    /// Wrap master.key using recipient ML-KEM-1024 public key and print backup capsule JSON to stdout.
    ExportMasterKeyBackup {
        /// Path to file containing recipient ML-KEM-1024 public key (base64).
        #[arg(long = "recipient-mlkem1024-pub")]
        recipient_pub: PathBuf,
    },
    /// Run the phone-mcpd daemon serving /mcp/readonly and /mcp/act over CNSA 2.0 PQC mTLS.
    Serve,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let paths = ModePaths::for_mode(cli.mode, cli.data_dir.as_deref());

    match cli.command {
        Commands::PeerCert {
            peer,
            apk_sha384,
            replace,
        } => peer_cert::run(cli.mode, &paths, peer, apk_sha384, replace).await,
        Commands::Authority { operation } => authority::run(&paths, operation),
        Commands::InitCsr { cn, sans } => cmd_init_csr(&paths, &cn, sans),
        Commands::ImportNorootKey {
            peer,
            from_clipboard,
            from_provider,
        } => cmd_import_noroot_key(cli.mode, &paths, peer, from_clipboard, from_provider).await,
        Commands::ExportMasterKeyBackup { recipient_pub } => {
            cmd_export_master_key_backup(&paths, &recipient_pub)
        }
        Commands::Serve => {
            init_tracing();
            cmd_serve(cli.mode, paths).await
        }
    }
}

fn init_tracing() {
    use tracing_subscriber::{EnvFilter, fmt};
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    fmt()
        .with_env_filter(filter)
        .with_target(false)
        .with_writer(std::io::stderr)
        .init();
}

fn cmd_init_csr(paths: &ModePaths, cn: &str, extra_sans: Vec<String>) -> Result<()> {
    sys_unix::disable_core_dumps()?;
    paths.ensure_dirs()?;

    let mut sans = vec![
        cn.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
    ];
    for s in extra_sans {
        let s = s.trim().to_string();
        if !s.is_empty() && !sans.contains(&s) {
            sans.push(s);
        }
    }

    let (server_key_pem, csr) = generate_server_key_and_csr(cn, &sans)?;
    write_secret_file(&paths.server_key_path, server_key_pem.as_bytes())?;

    // Ensure master.key exists during initial provisioning as well
    let _ = load_or_create_master_key(&paths.master_key_path)?;

    let out = serde_json::to_string(&csr)?;
    println!("{out}");
    Ok(())
}

fn decode_noroot_secret_bytes(raw: &str) -> Result<Zeroizing<[u8; 32]>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("noroot IPC key input is empty");
    }
    let decoded = if trimmed.len() == 64 && trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        Zeroizing::new(hex_decode(trimmed).context("noroot key must be valid hex")?)
    } else {
        let b64_bytes = base64::engine::general_purpose::STANDARD
            .decode(trimmed)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(trimmed))
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(trimmed))
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(trimmed))
            .context("noroot key must be 64-char hex or base64-encoded 32 bytes")?;
        Zeroizing::new(b64_bytes)
    };
    if decoded.len() != 32 {
        bail!(
            "noroot IPC key must decode to exactly 32 bytes (64 hex chars or 32-byte base64), got {} bytes",
            decoded.len()
        );
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn provider_secret(output: &[u8]) -> Result<Zeroizing<String>> {
    let text = std::str::from_utf8(output)?;
    let key = regex::Regex::new(r"(?:^|[\s{,])secret=([a-fA-F0-9]{64})(?:[,}\s]|$)")?
        .captures(text)
        .context("no shell pairing secret returned")?;
    Ok(Zeroizing::new(key[1].to_owned()))
}

async fn cmd_import_noroot_key(
    mode: RuntimeMode,
    paths: &ModePaths,
    peer: PeerRole,
    from_clipboard: bool,
    from_provider: bool,
) -> Result<()> {
    sys_unix::disable_core_dumps()?;
    anyhow::ensure!(
        mode == RuntimeMode::Shell,
        "import-noroot-key requires --mode shell"
    );
    anyhow::ensure!(
        !from_clipboard || peer == PeerRole::Bridge,
        "Only Manager pairs by clipboard. Use --from-provider for Display and Capture."
    );
    paths.ensure_dirs()?;

    let raw_input = if from_provider {
        let uri = match peer {
            PeerRole::Capture => "content://io.local.phonecapture.pair",
            PeerRole::VdHost => "content://io.local.vdhost.pair",
            PeerRole::Bridge => bail!("copy the Manager secret and use --from-clipboard"),
        };
        let output = tokio::process::Command::new("/system/bin/content")
            .args([
                "call",
                "--user",
                "0",
                "--uri",
                uri,
                "--method",
                "get_secret",
            ])
            .output()
            .await?;
        let raw = Zeroizing::new(output.stdout);
        anyhow::ensure!(output.status.success(), "pairing provider failed");
        provider_secret(&raw)?
    } else if from_clipboard {
        let cfg = DaemonConfig::load_or_default(&paths.config_path).unwrap_or_default();
        let android = AndroidBridge::with_paths(
            mode == RuntimeMode::Root,
            cfg.vdhost_package,
            paths.shell_helper_dex_path.clone(),
        );
        let snap_res = android.read_clipboard_raw(true).await;
        let snap = match snap_res {
            Ok(s) => s,
            Err(e) => {
                android.shutdown().await;
                return Err(e.context("read noroot IPC key from Android clipboard"));
            }
        };
        if !snap.ok {
            android.shutdown().await;
            bail!(
                "ShellHelper clipboard read failed: {}",
                snap.error.unwrap_or_else(|| "unknown".into())
            );
        }
        if snap.locked {
            android.shutdown().await;
            bail!(
                "device is locked; unlock the phone before running import-noroot-key --from-clipboard"
            );
        }
        let text = match snap.text {
            Some(t) if !t.trim().is_empty() => Zeroizing::new(t),
            _ => {
                android.shutdown().await;
                bail!(
                    "Android clipboard is empty or unreadable (ensure the pairing key is copied)"
                );
            }
        };
        let secret = match decode_noroot_secret_bytes(&text) {
            Ok(s) => s,
            Err(e) => {
                android.shutdown().await;
                return Err(e);
            }
        };
        let target_path = paths.noroot_secret_for(peer);
        let normalized = Zeroizing::new(hex_encode(secret.as_ref()));
        let saved = write_secret_file(target_path, normalized.as_bytes());
        let cleared = saved.is_ok() && android.clear_clipboard().await.is_ok();
        android.shutdown().await;
        saved?;
        println!("Imported 32-byte noroot IPC secret for peer '{peer}' (0600)");
        if !cleared {
            println!("CLIPBOARD_NOT_CLEARED: clear the phone clipboard manually");
        }
        return Ok(());
    } else {
        let mut input = Zeroizing::new(String::new());
        std::io::stdin()
            .read_to_string(&mut input)
            .context("read noroot IPC key from stdin")?;
        input
    };

    let secret = decode_noroot_secret_bytes(&raw_input)?;
    let target_path = paths.noroot_secret_for(peer);
    let normalized = Zeroizing::new(hex_encode(secret.as_ref()));
    write_secret_file(target_path, normalized.as_bytes())?;
    println!(
        "Imported 32-byte noroot IPC secret for peer '{peer}' to {} (0600)",
        target_path.display()
    );
    Ok(())
}

fn cmd_export_master_key_backup(paths: &ModePaths, recipient_pub_path: &Path) -> Result<()> {
    sys_unix::disable_core_dumps()?;
    let master_key = load_existing_master_key(&paths.master_key_path)?;
    let recipient_pub = std::fs::read_to_string(recipient_pub_path).with_context(|| {
        format!(
            "read ML-KEM-1024 recipient public key from {}",
            recipient_pub_path.display()
        )
    })?;
    let capsule = wrap_master_key_mlkem1024(recipient_pub.trim(), &master_key)?;
    println!("{}", serde_json::to_string(&capsule)?);
    Ok(())
}

fn load_existing_master_key(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let raw = Zeroizing::new(
        std::fs::read(path).with_context(|| format!("read master key {}", path.display()))?,
    );
    if raw.len() == 32 {
        let mut out = Zeroizing::new([0u8; 32]);
        out.copy_from_slice(&raw);
        return Ok(out);
    }
    let as_str =
        std::str::from_utf8(&raw).context("master.key is neither 32 raw bytes nor UTF-8 hex")?;
    let decoded = Zeroizing::new(hex_decode(as_str.trim())?);
    if decoded.len() != 32 {
        bail!("master.key decoded length {} != 32", decoded.len());
    }
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&decoded);
    Ok(out)
}

fn load_or_create_master_key(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    if path.exists() {
        return load_existing_master_key(path);
    }
    let key = random_bytes::<32>()?;
    let hex_key = Zeroizing::new(hex_encode(key.as_ref()));
    write_secret_file(path, hex_key.as_bytes())?;
    Ok(key)
}

fn build_dual_mcp_router(
    state: DaemonState,
    pin: Option<[u8; 48]>,
    allowed_hosts: Vec<String>,
    cancel: &CancellationToken,
) -> Router {
    let ro_cfg = StreamableHttpServerConfig::default()
        .with_allowed_hosts(allowed_hosts.clone())
        .with_cancellation_token(cancel.child_token());
    let ro_state = state.clone();
    let readonly_svc = StreamableHttpService::new(
        move || Ok(ReadonlyMcpServer::new(ro_state.clone(), pin)),
        LocalSessionManager::default().into(),
        ro_cfg,
    );

    let act_cfg = StreamableHttpServerConfig::default()
        .with_allowed_hosts(allowed_hosts)
        .with_cancellation_token(cancel.child_token());
    let act_state = state;
    let act_svc = StreamableHttpService::new(
        move || Ok(ActMcpServer::new(act_state.clone())),
        LocalSessionManager::default().into(),
        act_cfg,
    );

    Router::new()
        .nest_service("/mcp/readonly", readonly_svc)
        .nest_service("/mcp/act", act_svc)
}

async fn handle_internal_vd_pause(
    req: Request<Incoming>,
    state: DaemonState,
    auth: TlsSessionAuth,
    act_guard: ActAuthGuard,
) -> axum::response::Response {
    if req.method() != http::Method::POST {
        return axum::response::Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::empty())
            .unwrap();
    }
    if let Err(err_resp) = act_guard.authenticate_emergency_request(req, &auth).await {
        return err_resp;
    }

    let saved = state.update_kill_switch(|mut ks| {
        ks.act_paused = true;
        ks
    });
    let destroyed_count = state
        .destroy_all_vds(true, VdCloseReason::ClosedByPause)
        .await
        .unwrap_or(0);
    // Ensure VdStateEvent is pushed even when destroyed_count == 0
    if destroyed_count == 0 {
        let _ = state.write_health_file().await;
        state.notify_vd_state_changed().await;
    }

    if let Err(e) = saved {
        tracing::error!(error = %e, "paused in memory only");
        return axum::response::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("PAUSE_NOT_PERSISTED"))
            .unwrap();
    }
    let body = serde_json::json!({
        "ok": true,
        "act_paused": true,
        "destroyed_count": destroyed_count,
    })
    .to_string();
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap()
}

async fn handle_internal_vd_resume(
    req: Request<Incoming>,
    state: DaemonState,
    auth: TlsSessionAuth,
    act_guard: ActAuthGuard,
) -> axum::response::Response {
    if req.method() != http::Method::POST {
        return axum::response::Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .body(Body::empty())
            .unwrap();
    }
    if let Err(err_resp) = act_guard.authenticate_emergency_request(req, &auth).await {
        return err_resp;
    }

    if state
        .update_kill_switch(|mut ks| {
            ks.act_paused = false;
            ks
        })
        .is_err()
    {
        return axum::response::Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from("RESUME_NOT_PERSISTED"))
            .unwrap();
    }
    let _ = state.write_health_file().await;
    state.notify_vd_state_changed().await;

    let body = serde_json::json!({
        "ok": true,
        "act_paused": false,
    })
    .to_string();
    axum::response::Response::builder()
        .status(StatusCode::OK)
        .header(http::header::CONTENT_TYPE, "application/json")
        .header(http::header::CACHE_CONTROL, "no-store")
        .body(Body::from(body))
        .unwrap()
}

async fn dispatch_authed_http(
    req: Request<Incoming>,
    mut router: Router,
    state: DaemonState,
    auth: TlsSessionAuth,
    act_guard: ActAuthGuard,
    connection: ConnectionPermit,
) -> Result<axum::response::Response, std::convert::Infallible> {
    let path = req.uri().path();
    let renewal = path == "/internal/agent/renew" && req.method() == http::Method::POST;
    if !connection.admit_request(renewal) {
        return Ok(axum::response::Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::empty())
            .unwrap());
    }
    state.record_request();
    // Gateway transport metadata only. Never put this in a tool, resource
    // or notification. The receiving interface comes from the TCP socket.
    if path == "/internal/agent/lan" && req.method() == http::Method::HEAD {
        let mut reply = axum::response::Response::builder().header("cache-control", "no-store");
        let current = !connection.stop.is_cancelled()
            && AllowedClients::load(&state.paths.allowed_clients_path).is_ok_and(|clients| {
                still_authorized(
                    &clients,
                    &auth.cert_sha384,
                    auth.role,
                    auth.agent_id.as_deref(),
                )
            });
        if !current {
            return Ok(reply
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap());
        }
        if let Some(local) = req.extensions().get::<std::net::SocketAddr>()
            && let Some(addr) = lan::hint(&state, *local)
        {
            reply = reply.header("x-prism-lan", addr.to_string());
        }
        return Ok(reply
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap());
    }
    if renewal {
        let verified = match act_guard.authenticate_request(req, &auth).await {
            Err(e) => return Ok(e),
            Ok(v) => v,
        };
        let renew = async {
            anyhow::ensure!(
                state.is_agent() && !state.kill_switch().act_paused,
                "renewal disabled"
            );
            let bytes = axum::body::to_bytes(
                verified.into_body(),
                3 * phone_mcp_core::enrollment::MAX_REQUEST_BYTES,
            )
            .await?;
            let pin = phone_mcp_core::pqc::hex_encode(&auth.cert_sha384);
            let client = AllowedClients::load(&state.paths.allowed_clients_path)?;
            let c = client
                .find_by_sha384(&auth.cert_sha384)
                .context("unknown agent")?;
            anyhow::ensure!(
                c.policy.auto_renew
                    && c.expires_at
                        .is_some_and(phone_mcp_core::enrollment::renewal_due),
                "not due"
            );
            connection.begin_renewal()?;
            authority::local_command(
                &state.paths,
                state.mode,
                &["renew-due", "--sha384", &pin],
                &bytes,
            )
            .await
        }
        .await;
        return Ok(match renew {
            Ok(raw) => axum::response::Response::new(Body::from(raw)),
            Err(_) => axum::response::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap(),
        });
    }
    if path == "/mcp/readonly" || path.starts_with("/mcp/readonly/") {
        if !auth.role.allows_readonly() {
            return Ok(axum::response::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap());
        }
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(auth);
        req.extensions_mut().insert(connection.stop.clone());
        return router.call(req).await;
    }

    // A capability of this authenticated connection only. Legacy clients and
    // older daemons continue to require local desktop approval.
    if path == "/internal/agent/approval" && req.method() == http::Method::HEAD {
        let mut reply = axum::response::Response::builder().header("cache-control", "no-store");
        if !auth.role.allows_act() || connection.check(&state).is_err() {
            return Ok(reply
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap());
        }
        if connection.approval().uses_phone() {
            reply = reply.header("x-prism-approval", "phone-v1");
        }
        return Ok(reply
            .status(StatusCode::NO_CONTENT)
            .body(Body::empty())
            .unwrap());
    }
    if auth.role.allows_act()
        && state.is_agent()
        && (path == "/mcp/act"
            || path.starts_with("/mcp/act/")
            || path.starts_with("/internal/vd/"))
        && connection.check(&state).is_err()
    {
        return Ok(axum::response::Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::from("AGENT_CONTROL_DISABLED"))
            .unwrap());
    }
    if path == "/mcp/act" || path.starts_with("/mcp/act/") {
        return match act_guard.authenticate_request(req, &auth).await {
            Ok(mut authed_req) => {
                authed_req.extensions_mut().insert(connection);
                router.call(authed_req).await
            }
            Err(err_resp) => Ok(err_resp),
        };
    }

    if path == "/internal/vd/reopen" {
        // This launches an app. Use the regular signed Act path and rate limit.
        let request = match act_guard.authenticate_request(req, &auth).await {
            Ok(request) => request,
            Err(response) => return Ok(response),
        };
        let reply = |status, message: &'static str| {
            axum::response::Response::builder()
                .status(status)
                .header(http::header::CACHE_CONTROL, "no-store")
                .body(Body::from(message))
                .unwrap()
        };
        if request.method() != http::Method::POST {
            return Ok(reply(StatusCode::METHOD_NOT_ALLOWED, "POST_REQUIRED"));
        }
        let key = axum::body::to_bytes(request.into_body(), 1024)
            .await
            .ok()
            .and_then(|body| serde_json::from_slice(&body).ok());
        let Some(key) = key else {
            return Ok(reply(StatusCode::BAD_REQUEST, "INVALID_HANDOFF"));
        };
        if !state.has_handoff(key) {
            return Ok(reply(StatusCode::NOT_FOUND, "HANDOFF_EXPIRED"));
        }
        if connection.authorize_viewer(&state).await.is_err() {
            return Ok(reply(StatusCode::FORBIDDEN, "PHONE_APPROVAL_REQUIRED"));
        }
        return Ok(match state.reopen_handoff(key).await {
            Ok(_) => reply(StatusCode::NO_CONTENT, ""),
            Err(e) if e.to_string().starts_with("HANDOFF_EXPIRED") => {
                reply(StatusCode::NOT_FOUND, "HANDOFF_EXPIRED")
            }
            Err(e) if e.to_string().starts_with("FOREGROUND_CONFLICT") => {
                reply(StatusCode::CONFLICT, "FOREGROUND_CONFLICT")
            }
            Err(_) => reply(StatusCode::FORBIDDEN, "HANDOFF_UNAVAILABLE"),
        });
    }

    if state.is_agent() && matches!(path, "/internal/vd/pause" | "/internal/vd/resume") {
        return Ok(axum::response::Response::builder()
            .status(StatusCode::FORBIDDEN)
            .body(Body::from("PHONE_OWNER_REQUIRED"))
            .unwrap());
    }
    if path == "/internal/vd/pause" {
        return Ok(handle_internal_vd_pause(req, state, auth, act_guard).await);
    }

    if path == "/internal/vd/resume" {
        return Ok(handle_internal_vd_resume(req, state, auth, act_guard).await);
    }

    if let Some(route) = vd_internal::parse_internal_vd_route(path) {
        return Ok(
            vd_internal::dispatch_internal_vd_route(route, req, state, auth, connection).await,
        );
    }

    // Strictly 404 all other paths (no unauthenticated/authenticated /healthz and no legacy /internal/vd/.../frame over TCP)
    Ok(axum::response::Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap())
}

use state::approval::ConnectionPermit;

fn still_authorized(
    clients: &AllowedClients,
    pin: &[u8; 48],
    role: phone_mcp_core::types::ClientRole,
    agent_id: Option<&str>,
) -> bool {
    clients
        .find_by_sha384(pin)
        .is_some_and(|client| client.role == role && client.scope() == agent_id)
}

async fn cmd_serve(mode: RuntimeMode, paths: ModePaths) -> Result<()> {
    sys_unix::disable_core_dumps()?;
    paths.ensure_dirs()?;
    sys_unix::ensure_dir_0700(&paths.tmp_dir)?;

    // Explicit TMPDIR for Android musl (no /tmp on Android) before opening SQLite
    // SAFETY: called during single-threaded startup before worker threads use temp_dir().
    unsafe {
        std::env::set_var("TMPDIR", &paths.tmp_dir);
    }

    let config = DaemonConfig::load_or_default(&paths.config_path)?;
    let rules_file = RulesFile::load_or_default(&paths.rules_path)?;
    let master_key = load_or_create_master_key(&paths.master_key_path)?;

    let ca_pem = std::fs::read(&paths.ca_cert_path)
        .with_context(|| format!("read CA cert {}", paths.ca_cert_path.display()))?;
    let srv_cert_pem = std::fs::read(&paths.server_cert_path)
        .with_context(|| format!("read server cert {}", paths.server_cert_path.display()))?;
    let srv_key_pem = authority::server_key(&paths, &srv_cert_pem)?;
    let mut current_cert = srv_cert_pem.clone();
    let tls_cfg = build_server_tls_config(&ca_pem, &srv_cert_pem, &srv_key_pem)?;
    let mut acceptor = TlsAcceptor::from(tls_cfg);

    // Ensure allowed_clients.toml exists and parses cleanly at startup
    let initial_clients = AllowedClients::load(&paths.allowed_clients_path)
        .with_context(|| format!("load allowlist {}", paths.allowed_clients_path.display()))?;

    let state = DaemonState::new(
        mode,
        paths.clone(),
        config.clone(),
        master_key,
        rules_file.rules,
    )?;
    state.write_health_file().await?;

    let cancel = CancellationToken::new();

    // 0. Async ShellHelper stdout event consumer (vd_task_handoff / vd_human_input / vd_resized / WorkerStarted)
    state.spawn_shell_event_consumer(cancel.clone());

    // 1. Background IPC supervisors for Prism, capture, and VD Host
    bridge_ipc::spawn_peer_supervisors(state.clone(), cancel.clone());

    // 2. Background TTL reaper (default 7 days) + periodic health.json refresh
    {
        let bg_state = state.clone();
        let bg_cancel = cancel.clone();
        tokio::spawn(async move {
            let mut health_tick = tokio::time::interval(Duration::from_secs(15));
            let mut ttl_tick = tokio::time::interval(Duration::from_secs(3_600));
            loop {
                tokio::select! {
                    _ = bg_cancel.cancelled() => break,
                    _ = health_tick.tick() => {
                        let _ = bg_state.reap_idle_vds().await;
                        let _ = bg_state.write_health_file().await;
                    }
                    _ = ttl_tick.tick() => {
                        match bg_state.reap_events().await {
                            Ok(n) if n > 0 => {
                                tracing::info!(purged = n, "TTL event reaper purged expired rows");
                                bg_state.capture_changed();
                            },
                            Ok(_) => {}
                            Err(e) => tracing::warn!(error = %e, "TTL event reaper failed"),
                        }
                    }
                }
            }
        });
    }

    // 3. Mount two physically isolated rmcp StreamableHttpServices: /mcp/readonly & /mcp/act
    let mut allowed_hosts = config.allowed_hosts.clone();
    for required in ["cas.phone-mcp.internal", "localhost", "127.0.0.1"] {
        if !allowed_hosts.iter().any(|h| h == required) {
            allowed_hosts.push(required.to_string());
        }
    }
    // MCP session IDs and resumable SSE queues are local to one authenticated
    // leaf. A valid client can never resume another client's session.
    type Sessions = std::collections::HashMap<
        ([u8; 48], phone_mcp_core::types::ClientRole, Option<String>),
        (
            Router,
            CancellationToken,
            phone_mcp_core::config::AgentPolicy,
        ),
    >;
    let sessions = Arc::new(parking_lot::Mutex::new(Sessions::new()));
    let act_guard = ActAuthGuard::default();

    let listener = TcpListener::bind(&config.listen_addr)
        .await
        .with_context(|| format!("bind TLS listener on {}", config.listen_addr))?;
    tracing::info!(
        mode = %mode,
        listen = %config.listen_addr,
        data_dir = %paths.data_dir.display(),
        "phone-mcpd listening (CNSA 2.0 SECP384R1MLKEM1024 + ML-DSA-87 mTLS, /mcp/readonly + /mcp/act)"
    );

    let mut lan_rx = state.lan.subscribe();
    let mut lan_listener = lan_rx.borrow_and_update().clone();
    let mut lan_sessions = CancellationToken::new();
    let mut lan_tick = tokio::time::interval(Duration::from_secs(2));
    lan_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let allowlist_path = Arc::new(paths.allowed_clients_path.clone());
    let (clients_tx, clients_rx) = tokio::sync::watch::channel(initial_clients);
    let mut reload = tokio::time::interval(Duration::from_millis(500));
    reload.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                tracing::info!("shutdown signal received");
                break;
            }
            _ = reload.tick() => {
                // A missing or unreadable policy revokes all existing connections.
                let latest = AllowedClients::load(&allowlist_path).unwrap_or_default();
                if let Ok(cert) = std::fs::read(&paths.server_cert_path)
                    && cert != current_cert
                {
                    let key = authority::server_key(&paths, &cert)?;
                    acceptor = TlsAcceptor::from(build_server_tls_config(&ca_pem, &cert, &key)?);
                    current_cert = cert;
                }
                // A handshake can observe a temporary file update between two identical
                // polls. Revalidate its pin even if this snapshot matches the last poll.
                sessions.lock().retain(|(pin, role, agent_id), (_, token, policy)| {
                    let keep = still_authorized(&latest, pin, *role, agent_id.as_deref())
                        && latest.find_by_sha384(pin).is_some_and(|entry| &entry.policy == policy);
                    if !keep {
                        token.cancel();
                    }
                    keep
                });
                clients_tx.send_replace(latest);
            }
            _ = lan_rx.changed() => {
                lan_sessions.cancel();
                lan_sessions = CancellationToken::new();
                lan_listener = lan_rx.borrow_and_update().clone();
                lan_tick.reset_immediately();
            }
            _ = lan_tick.tick(), if lan_listener.is_some() => {
                if let Some(current) = &lan_listener {
                    // A delayed tick must never close or advertise a replacement.
                    state.lan.send_if_modified(|active| {
                        if active.as_ref().is_some_and(|v| Arc::ptr_eq(current, v)) && !current.tick() {
                            *active = None;
                            return true;
                        }
                        false
                    });
                }
            }
            (accept_res, remote) = async {
                tokio::select! {
                    a = listener.accept() => (a, false),
                    b = async {
                        match &lan_listener {
                            Some(l) => l.tcp.accept().await,
                            None => std::future::pending().await,
                        }
                    } => (b, true),
                }
            } => {
                if remote && (lan_rx.has_changed().unwrap_or(true)
                    || !lan_listener.as_ref().is_some_and(|l| l.current())) {
                    continue;
                }
                let lan_cancel = lan_sessions.clone();
                let (tcp, peer_addr) = match accept_res {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(error = %e, "TCP accept error");
                        continue;
                    }
                };
                let _ = tcp.set_nodelay(true);
                let local_address = tcp.local_addr().ok();
                let acceptor = acceptor.clone();
                let sessions = sessions.clone();
                let allowed_hosts = allowed_hosts.clone();
                let parent = cancel.clone();
                let conn_state = state.clone();
                let act_guard = act_guard.clone();
                let allowlist_path = allowlist_path.clone();
                let mut clients = clients_rx.clone();
                clients.mark_unchanged();

                tokio::spawn(async move {
                    let tls_stream = match tokio::time::timeout(
                        Duration::from_secs(10),
                        acceptor.accept(tcp),
                    ).await {
                        Ok(Ok(s)) => s,
                        Ok(Err(e)) => {
                            tracing::debug!(%peer_addr, error = %e, "mTLS handshake rejected");
                            return;
                        }
                        Err(_) => {
                            tracing::debug!(%peer_addr, "mTLS handshake timeout");
                            return;
                        }
                    };

                    // Reload allowlist per connection so `phone-mcp-ctl revoke/rotate` takes effect immediately
                    let allowlist = match AllowedClients::load(allowlist_path.as_ref()) {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::error!(error = %e, "failed to load allowed_clients.toml; rejecting connection");
                            return;
                        }
                    };
                    let session_auth = match extract_server_session_auth(tls_stream.get_ref().1, &allowlist) {
                        Ok(a) => a,
                        Err(e) => {
                            tracing::warn!(%peer_addr, error = %e, "mTLS client fingerprint rejected");
                            return;
                        }
                    };

                    tracing::debug!(
                        %peer_addr,
                        client = %session_auth.client_label,
                        role = %session_auth.role,
                        "accepted CNSA 2.0 PQC mTLS connection"
                    );

                    let pin = session_auth.cert_sha384;
                    let role = session_auth.role;
                    let agent_id = session_auth.agent_id.clone();
                    let conn_state = conn_state.for_agent(agent_id.clone());
                    let _session = conn_state.session_open(remote);
                    let Some(original_policy) = allowlist.find_by_sha384(&pin).map(|c| c.policy.clone()) else { return };
                    // Never reuse a tool catalog or queued notifications from an
                    // earlier policy, even before the next allowlist poll.
                    let app = {
                        let mut sessions = sessions.lock();
                        let key = (pin, role, agent_id.clone());
                        if let Some((_, token, policy)) = sessions.get(&key)
                            && *policy != original_policy
                        {
                            token.cancel();
                            sessions.remove(&key);
                        }
                        sessions.entry(key).or_insert_with(|| {
                            let token = parent.child_token();
                            let router = build_dual_mcp_router(conn_state.clone(), Some(pin), allowed_hosts, &token);
                            (router, token, original_policy.clone())
                        }).0.clone()
                    };
                    // The initial connection check read the current file, which may be
                    // newer than the watch channel. Only apply subsequent updates.
                    let revoked = CancellationToken::new();
                    let permit = ConnectionPermit::new(revoked.clone(),allowlist.find_by_sha384(&pin)
                        .filter(|c| c.scope().is_some() && c.role.allows_act()).cloned());
                    let connection_use = permit.clone();
                    let svc = tower::service_fn(move |mut req: Request<Incoming>| {
                        if let Some(local) = local_address {
                            req.extensions_mut().insert(local);
                        }
                        dispatch_authed_http(
                            req,
                            app.clone(),
                            conn_state.clone(),
                            session_auth.clone(),
                            act_guard.clone(),
                            permit.clone(),
                        )
                    });

                    let io = TokioIo::new(tls_stream);
                    let hyper_svc = TowerToHyperService::new(svc);
                    let builder = AutoServerBuilder::new(TokioExecutor::new());
                    let connection = builder.serve_connection(io, hyper_svc);
                    tokio::pin!(connection);
                    loop {
                        tokio::select! {
                            biased;
                            _ = revoked.cancelled() => break,
                            _ = lan_cancel.cancelled(), if remote => break,
                            changed = clients.changed() => {
                                if changed.is_err() { break; }
                                let finish_renewal = {
                                    let latest = clients.borrow_and_update();
                                    if latest.find_by_sha384(&pin).map(|c| &c.policy) == Some(&original_policy)
                                        && still_authorized(&latest, &pin, role, agent_id.as_deref())
                                    {
                                        continue;
                                    }
                                    connection_use.can_finish_renewal(&latest)
                                };
                                // The authority commits the replacement pins before returning
                                // the grant. Only its single signed POST may finish draining.
                                if finish_renewal {
                                    connection.as_mut().graceful_shutdown();
                                    tokio::select! {
                                        biased;
                                        _ = revoked.cancelled() => (),
                                        _ = parent.cancelled() => (),
                                        _ = lan_cancel.cancelled(), if remote => (),
                                        _ = clients.wait_for(|v| !connection_use.can_finish_renewal(v)) => (),
                                        _ = tokio::time::timeout(Duration::from_secs(5), &mut connection) => (),
                                    }
                                }
                                tracing::info!("closing connection after client authorization change");
                                break;
                            }
                            result = &mut connection => {
                                if let Err(e) = result {
                                    tracing::debug!(%peer_addr, error = %e, "HTTP connection closed");
                                }
                                break;
                            }
                        }
                    }
                    revoked.cancel();
                });
            }
        }
    }

    cancel.cancel();
    let _ = state
        .destroy_all_vds(true, VdCloseReason::ClosedByPause)
        .await;
    state.android.shutdown().await;
    state.store.shutdown();
    let _ = state.write_health_file().await;
    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    use http_body_util::{BodyExt, Full};
    use hyper::body::Bytes;
    use phone_mcp_core::pqc::{
        ACT_MAX_BODY_BYTES, HEADER_ACT_NONCE, HEADER_ACT_SIG, HEADER_ACT_TS, build_act_transcript,
        build_client_tls_config, export_client_keying_material, generate_act_nonce,
        generate_root_ca, issue_client_cert, parse_sha384_hex, sha384, sign_act_request,
        verify_and_sign_server_csr,
    };
    use phone_mcp_core::types::{ClientRole, EventSource, KillSwitch};
    use rustls::pki_types::ServerName;
    use tempfile::tempdir;
    use tokio_rustls::TlsConnector;

    use crate::storage::NewEvent;

    #[test]
    fn existing_connection_requires_current_pin_and_role() {
        let mut clients = AllowedClients::default();
        let old = [12; 48];
        let current = [13; 48];
        clients.add_or_update("one", hex_encode(&old), ClientRole::Act);
        assert!(still_authorized(&clients, &old, ClientRole::Act, None));
        clients.add_or_update("one", hex_encode(&old), ClientRole::Readonly);
        assert!(!still_authorized(&clients, &old, ClientRole::Act, None));
        clients.clients.clear();
        clients.add_or_update("two", hex_encode(&current), ClientRole::Act);
        assert!(!still_authorized(
            &clients,
            &old,
            ClientRole::Readonly,
            None
        ));
        assert!(still_authorized(&clients, &current, ClientRole::Act, None));
    }

    #[tokio::test]
    async fn end_to_end_pqc_mtls_h2_mcp_readonly_and_404_isolation() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();

        // 1. Offline ML-DSA-87 CA + on-device CSR + client-readonly cert
        let ca = generate_root_ca("Test Phone-MCP CA", 365).unwrap();
        let (srv_key_pem, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into(), "localhost".into()],
        )
        .unwrap();
        let (srv_cert_pem, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (cli_cert_pem, cli_key_pem, cli_fp_hex) = issue_client_cert(
            "mac-readonly",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            90,
        )
        .unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_or_update("mac-readonly", &cli_fp_hex, ClientRole::Readonly);

        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x77u8; 32]),
            vec![],
        )
        .unwrap();
        state
            .store
            .insert_event(NewEvent {
                source: EventSource::ManualNote,
                package: "manual".into(),
                app_label: "Local Note".into(),
                conv_key: "manual:inbox".into(),
                title: "灵感".into(),
                sender: "self".into(),
                text: "验证后量子只读接口".into(),
                category: Some("note".into()),
                is_group: false,
                posted_at_ms: 1_700_000_000_000,
                captured_at_ms: 1_700_000_000_100,
                silently_dismissed: false,
                pseudonymize: false,
            })
            .await
            .unwrap();

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            cli_cert_pem.as_bytes(),
            cli_key_pem.as_bytes(),
            parse_sha384_hex(&srv_fp_hex).unwrap(),
        )
        .unwrap();

        let mcp_cfg = StreamableHttpServerConfig::default().with_allowed_hosts([
            "cas.phone-mcp.internal",
            "localhost",
            "127.0.0.1",
        ]);
        let factory_state = state.clone();
        let ro_svc = StreamableHttpService::new(
            move || Ok(ReadonlyMcpServer::new(factory_state.clone(), None)),
            LocalSessionManager::default().into(),
            mcp_cfg,
        );
        let app = Router::new().nest_service("/mcp/readonly", ro_svc);

        let (srv_io, cli_io) = tokio::io::duplex(256 * 1024);
        let acceptor = TlsAcceptor::from(srv_cfg);
        let (exp_tx, exp_rx) = tokio::sync::oneshot::channel();

        let srv_task = tokio::spawn(async move {
            let tls = acceptor.accept(srv_io).await.unwrap();
            let auth = extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap();
            let _ = exp_tx.send(auth.exporter_key.clone());
            let svc = tower::service_fn(move |mut req: Request<Incoming>| {
                let mut router = app.clone();
                let auth = auth.clone();
                async move {
                    let path = req.uri().path();
                    if path != "/mcp/readonly" && !path.starts_with("/mcp/readonly/") {
                        return Ok::<_, std::convert::Infallible>(
                            axum::response::Response::builder()
                                .status(StatusCode::NOT_FOUND)
                                .body(axum::body::Body::empty())
                                .unwrap(),
                        );
                    }
                    req.extensions_mut().insert(auth);
                    router.call(req).await
                }
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                .await;
        });

        let cli_tls = TlsConnector::from(cli_cfg)
            .connect(
                ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                cli_io,
            )
            .await
            .unwrap();
        assert_eq!(cli_tls.get_ref().1.alpn_protocol(), Some(&b"h2"[..]));
        let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();

        let (mut sender, conn_driver) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                .await
                .unwrap();
        let driver_task = tokio::spawn(async move {
            let _ = conn_driver.await;
        });

        // Verify /healthz is 404 (not exposed over TCP)
        let hz_req = Request::builder()
            .method("GET")
            .uri("https://cas.phone-mcp.internal/healthz")
            .body(Full::new(Bytes::new()))
            .unwrap();
        let hz_resp = sender.send_request(hz_req).await.unwrap();
        assert_eq!(hz_resp.status(), StatusCode::NOT_FOUND);

        // MCP initialize over HTTP/2
        let init_req = Request::builder()
            .method("POST")
            .uri("https://cas.phone-mcp.internal/mcp/readonly")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Full::new(Bytes::from(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "initialize",
                    "params": {
                        "protocolVersion": "2025-03-26",
                        "capabilities": {},
                        "clientInfo": { "name": "test-client", "version": "0.1.0" }
                    }
                })
                .to_string(),
            )))
            .unwrap();
        let init_resp = sender.send_request(init_req).await.unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let sid = init_resp
            .headers()
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = init_resp.into_body().collect().await.unwrap();

        // notifications/initialized
        let notif_req = Request::builder()
            .method("POST")
            .uri("https://cas.phone-mcp.internal/mcp/readonly")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid)
            .body(Full::new(Bytes::from(
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )))
            .unwrap();
        let notif_resp = sender.send_request(notif_req).await.unwrap();
        assert!(notif_resp.status().is_success());
        let _ = notif_resp.into_body().collect().await.unwrap();

        // tools/list -> must expose ONLY our 6 readonly tools (zero mutating/act tools!)
        let list_req = Request::builder()
            .method("POST")
            .uri("https://cas.phone-mcp.internal/mcp/readonly")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid)
            .body(Full::new(Bytes::from(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#,
            )))
            .unwrap();
        let list_resp = sender.send_request(list_req).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_body = String::from_utf8(
            list_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        for expected in [
            "list_conversations",
            "query_notifications",
            "list_capture_rules",
            "get_screen_tree",
            "get_screen_image",
            "wait_for",
        ] {
            assert!(list_body.contains(expected), "missing tool {expected}");
        }
        assert!(!list_body.contains("consume_inbox"));
        assert!(!list_body.contains("manage_capture_rules"));

        // tools/call query_notifications with CJK FTS5 search
        let call_req = Request::builder()
            .method("POST")
            .uri("https://cas.phone-mcp.internal/mcp/readonly")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid)
            .body(Full::new(Bytes::from(
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": 3,
                    "method": "tools/call",
                    "params": {
                        "name": "query_notifications",
                        "arguments": { "fts_query": "后量子" }
                    }
                })
                .to_string(),
            )))
            .unwrap();
        let call_resp = sender.send_request(call_req).await.unwrap();
        assert_eq!(call_resp.status(), StatusCode::OK);
        let call_body = String::from_utf8(
            call_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(call_body.contains("验证后量子只读接口"));

        // resources/read phone://rules
        let res_req = Request::builder()
            .method("POST")
            .uri("https://cas.phone-mcp.internal/mcp/readonly")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-session-id", &sid)
            .body(Full::new(Bytes::from(
                r#"{"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"phone://rules"}}"#,
            )))
            .unwrap();
        let res_resp = sender.send_request(res_req).await.unwrap();
        assert_eq!(res_resp.status(), StatusCode::OK);
        let res_body = String::from_utf8(
            res_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(res_body.contains("phone://rules"));

        // get_screen_tree & get_screen_image on a recently handed-off VD surface VD_HANDED_OFF_TO_USER
        let wgen = state.android.worker_generation();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 7,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("tv.danmaku.bili".into()),
                app_label: Some("哔哩哔哩".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        let _ = state
            .destroy_vd_by_id(Some(7), false, VdCloseReason::HandedOffToUser)
            .await
            .unwrap();
        for (req_id, tool_name) in [(5, "get_screen_tree"), (6, "get_screen_image")] {
            let vd_ro_req = Request::builder()
                .method("POST")
                .uri("https://cas.phone-mcp.internal/mcp/readonly")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-session-id", &sid)
                .body(Full::new(Bytes::from(
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "method": "tools/call",
                        "params": {
                            "name": tool_name,
                            "arguments": { "display_id": 7 }
                        }
                    })
                    .to_string(),
                )))
                .unwrap();
            let vd_ro_resp = sender.send_request(vd_ro_req).await.unwrap();
            let vd_ro_body = String::from_utf8(
                vd_ro_resp
                    .into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
            )
            .unwrap();
            assert!(
                vd_ro_body.contains("VD_HANDED_OFF_TO_USER")
                    && vd_ro_body.contains("tv.danmaku.bili"),
                "expected VD_HANDED_OFF_TO_USER for {tool_name}, got: {vd_ro_body}"
            );
        }

        drop(sender);
        driver_task.abort();
        srv_task.abort();
        let srv_exporter = exp_rx.await.unwrap();
        assert_eq!(srv_exporter.as_ref(), cli_exporter.as_ref());
        state.store.shutdown();
    }

    fn signed_post(
        uri: &str,
        sid: &str,
        ts: i64,
        nonce: &str,
        exporter: &[u8; 32],
        body: &[u8],
        key_pem: &str,
    ) -> Request<Full<Bytes>> {
        let method = "POST";
        let parsed_uri: http::Uri = uri.parse().unwrap();
        let path = parsed_uri.path();
        let query = parsed_uri.query().unwrap_or("");
        let body_hash = sha384(body);
        let transcript =
            build_act_transcript(method, path, query, sid, ts, nonce, exporter, &body_hash);
        let sig = sign_act_request(key_pem, &transcript).unwrap();

        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header(HEADER_ACT_TS, ts.to_string())
            .header(HEADER_ACT_NONCE, nonce)
            .header(HEADER_ACT_SIG, sig);
        if !sid.is_empty() {
            b = b.header("mcp-session-id", sid);
        }
        b.body(Full::new(Bytes::copy_from_slice(body))).unwrap()
    }

    #[tokio::test]
    async fn end_to_end_act_auth_channel_binding_and_fail_closed_elicitation() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();

        let ca = generate_root_ca("Test Phase2 CA", 365).unwrap();
        let (srv_key_pem, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into(), "localhost".into()],
        )
        .unwrap();
        let (srv_cert_pem, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (ro_cert_pem, ro_key_pem, ro_fp_hex) = issue_client_cert(
            "mac-readonly",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            90,
        )
        .unwrap();
        let (act_cert_pem, act_key_pem, act_fp_hex) =
            issue_client_cert("mac-act", ClientRole::Act, &ca.ca_key_pem, &ca.ca_meta, 30).unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_or_update("mac-readonly", &ro_fp_hex, ClientRole::Readonly);
        allowlist.add_or_update("mac-act", &act_fp_hex, ClientRole::Act);

        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x88u8; 32]),
            vec![],
        )
        .unwrap();
        state
            .store
            .insert_event(NewEvent {
                source: EventSource::ManualNote,
                package: "manual".into(),
                app_label: "Local Note".into(),
                conv_key: "manual:inbox".into(),
                title: "Phase2".into(),
                sender: "self".into(),
                text: "测试 Phase 2 消费与删除保护".into(),
                category: Some("note".into()),
                is_group: false,
                posted_at_ms: 1_700_000_000_000,
                captured_at_ms: 1_700_000_000_100,
                silently_dismissed: false,
                pseudonymize: false,
            })
            .await
            .unwrap();

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let srv_pin = parse_sha384_hex(&srv_fp_hex).unwrap();
        let ro_cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            ro_cert_pem.as_bytes(),
            ro_key_pem.as_bytes(),
            srv_pin,
        )
        .unwrap();
        let act_cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            act_cert_pem.as_bytes(),
            act_key_pem.as_bytes(),
            srv_pin,
        )
        .unwrap();

        let cancel = CancellationToken::new();
        let app = build_dual_mcp_router(
            state.clone(),
            None,
            vec![
                "cas.phone-mcp.internal".into(),
                "localhost".into(),
                "127.0.0.1".into(),
            ],
            &cancel,
        );
        let act_guard = ActAuthGuard::new(600.0, 60.0);
        let acceptor = TlsAcceptor::from(srv_cfg);

        // --- A. client-readonly MUST get 403 Forbidden on /mcp/act and /internal/vd/pause,
        //        while GET /internal/vd/active/frame returns 204 when no VD is active ---
        {
            let (srv_io, cli_io) = tokio::io::duplex(256 * 1024);
            let acc = acceptor.clone();
            let al = allowlist.clone();
            let router = app.clone();
            let st = state.clone();
            let guard = act_guard.clone();
            let srv = tokio::spawn(async move {
                let tls = acc.accept(srv_io).await.unwrap();
                let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
                let svc = tower::service_fn(move |req: Request<Incoming>| {
                    dispatch_authed_http(
                        req,
                        router.clone(),
                        st.clone(),
                        auth.clone(),
                        guard.clone(),
                        ConnectionPermit::new(CancellationToken::new(), None),
                    )
                });
                let _ = AutoServerBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                    .await;
            });

            let cli_tls = TlsConnector::from(ro_cli_cfg)
                .connect(
                    ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                    cli_io,
                )
                .await
                .unwrap();
            let ro_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
            let (mut sender, drv) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                    .await
                    .unwrap();
            let drv_h = tokio::spawn(async move {
                let _ = drv.await;
            });

            let req = Request::builder()
                .method("POST")
                .uri("https://cas.phone-mcp.internal/mcp/act")
                .body(Full::new(Bytes::from("{}")))
                .unwrap();
            let resp = sender.send_request(req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::FORBIDDEN);

            // client-readonly MUST get 403 on POST /internal/vd/pause AND POST /internal/vd/resume
            let pause_ro_req = signed_post(
                "https://cas.phone-mcp.internal/internal/vd/pause",
                "",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64,
                &generate_act_nonce().unwrap(),
                &ro_exporter,
                b"",
                &ro_key_pem,
            );
            let pause_ro_resp = sender.send_request(pause_ro_req).await.unwrap();
            assert_eq!(pause_ro_resp.status(), StatusCode::FORBIDDEN);

            let resume_ro_req = signed_post(
                "https://cas.phone-mcp.internal/internal/vd/resume",
                "",
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs() as i64,
                &generate_act_nonce().unwrap(),
                &ro_exporter,
                b"",
                &ro_key_pem,
            );
            let resume_ro_resp = sender.send_request(resume_ro_req).await.unwrap();
            assert_eq!(resume_ro_resp.status(), StatusCode::FORBIDDEN);
            let reopen = signed_post(
                "https://cas.phone-mcp.internal/internal/vd/reopen",
                "",
                now_epoch_ms() / 1_000,
                &generate_act_nonce().unwrap(),
                &ro_exporter,
                br#"{"display_id":3,"closed_at_ms":123}"#,
                &ro_key_pem,
            );
            assert_eq!(
                sender.send_request(reopen).await.unwrap().status(),
                StatusCode::FORBIDDEN
            );

            // Legacy GET /internal/vd/.../frame endpoints MUST be removed (404 Not Found)
            for removed_uri in [
                "https://cas.phone-mcp.internal/internal/vd/active/frame?max_width=480&quality=65",
                "https://cas.phone-mcp.internal/internal/vd/3/frame",
            ] {
                let frame_ro_req = Request::builder()
                    .method("GET")
                    .uri(removed_uri)
                    .body(Full::new(Bytes::new()))
                    .unwrap();
                let frame_ro_resp = sender.send_request(frame_ro_req).await.unwrap();
                assert_eq!(frame_ro_resp.status(), StatusCode::NOT_FOUND);
            }

            drv_h.abort();
            srv.abort();
        }

        // --- B. client-act full channel-bound verification + tamper/replay/size/elicitation + internal VD routes ---
        let (srv_io, cli_io) = tokio::io::duplex(512 * 1024);
        let acc = acceptor.clone();
        let al = allowlist.clone();
        let router = app.clone();
        let st = state.clone();
        let guard = act_guard.clone();
        let srv = tokio::spawn(async move {
            let tls = acc.accept(srv_io).await.unwrap();
            let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
            let svc = tower::service_fn(move |req: Request<Incoming>| {
                dispatch_authed_http(
                    req,
                    router.clone(),
                    st.clone(),
                    auth.clone(),
                    guard.clone(),
                    ConnectionPermit::new(CancellationToken::new(), None),
                )
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                .await;
        });

        let cli_tls = TlsConnector::from(act_cli_cfg)
            .connect(
                ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                cli_io,
            )
            .await
            .unwrap();
        let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
        let (mut sender, drv) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                .await
                .unwrap();
        let drv_h = tokio::spawn(async move {
            let _ = drv.await;
        });

        let now_ts = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        };
        let act_uri = "https://cas.phone-mcp.internal/mcp/act";

        // 1. Valid signed MCP initialize
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-act-client", "version": "0.1.0" }
            }
        })
        .to_string();
        let init_nonce = generate_act_nonce().unwrap();
        let init_ts = now_ts();
        let init_req = signed_post(
            act_uri,
            "",
            init_ts,
            &init_nonce,
            &cli_exporter,
            init_body.as_bytes(),
            &act_key_pem,
        );
        let init_resp = sender.send_request(init_req).await.unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let sid = init_resp
            .headers()
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = init_resp.into_body().collect().await.unwrap();

        // 2. Replayed nonce MUST be rejected 401
        let replay_req = signed_post(
            act_uri,
            "",
            init_ts,
            &init_nonce,
            &cli_exporter,
            init_body.as_bytes(),
            &act_key_pem,
        );
        let replay_resp = sender.send_request(replay_req).await.unwrap();
        assert_eq!(replay_resp.status(), StatusCode::UNAUTHORIZED);

        // 3. Expired timestamp (-120s) MUST be rejected 401
        let expired_req = signed_post(
            act_uri,
            &sid,
            now_ts() - 120,
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            b"{}",
            &act_key_pem,
        );
        assert_eq!(
            sender.send_request(expired_req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // 4. Wrong exporter key (channel binding violation) MUST be rejected 401
        let wrong_exp = [0x00u8; 32];
        let bad_exp_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &wrong_exp,
            b"{}",
            &act_key_pem,
        );
        assert_eq!(
            sender.send_request(bad_exp_req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // 4b. Tampered ML-DSA-87 signature MUST be rejected 401
        let mut tampered_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            b"{}",
            &act_key_pem,
        );
        let orig_sig = tampered_req
            .headers()
            .get(HEADER_ACT_SIG)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let mut flipped = orig_sig.into_bytes();
        flipped[0] = if flipped[0] == b'A' { b'B' } else { b'A' };
        tampered_req.headers_mut().insert(
            HEADER_ACT_SIG,
            http::HeaderValue::from_bytes(&flipped).unwrap(),
        );
        assert_eq!(
            sender.send_request(tampered_req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // 5. Oversized body (>256 KiB) MUST be rejected 413
        let big_body = vec![b'x'; ACT_MAX_BODY_BYTES + 64];
        let big_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            &big_body,
            &act_key_pem,
        );
        assert_eq!(
            sender.send_request(big_req).await.unwrap().status(),
            StatusCode::PAYLOAD_TOO_LARGE
        );

        // 6. Send notifications/initialized & list all 8 /mcp/act tools
        let notif_body = br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#;
        let notif_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            notif_body,
            &act_key_pem,
        );
        assert!(
            sender
                .send_request(notif_req)
                .await
                .unwrap()
                .status()
                .is_success()
        );

        let list_body = br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let list_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            list_body,
            &act_key_pem,
        );
        let list_resp = sender.send_request(list_req).await.unwrap();
        assert_eq!(list_resp.status(), StatusCode::OK);
        let list_text = String::from_utf8(
            list_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        for tool_name in [
            "consume_inbox",
            "manage_capture_rules",
            "manage_virtual_display",
            "read_scroll_feed",
            "tap",
            "swipe",
            "input_text",
            "press_key",
            "launch_app",
            "batch",
            "handoff",
        ] {
            assert!(
                list_text.contains(tool_name),
                "missing /mcp/act tool {tool_name}"
            );
        }
        assert!(
            list_text.contains("display_id"),
            "missing display_id in /mcp/act tool schemas"
        );

        // 6b. manage_virtual_display(op=status) returns inactive VD info cleanly
        let vd_status_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 21,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "status" }
            }
        })
        .to_string();
        let vd_status_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                vd_status_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(vd_status_resp.status(), StatusCode::OK);
        let vd_status_txt = String::from_utf8(
            vd_status_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            vd_status_txt.contains("idle_timeout_secs"),
            "got: {vd_status_txt}"
        );
        assert!(vd_status_txt.contains("600"), "got: {vd_status_txt}");
        assert!(
            vd_status_txt.contains("allow_lockscreen_vd"),
            "got: {vd_status_txt}"
        );
        assert!(vd_status_txt.contains("false"), "got: {vd_status_txt}");

        // 6b2. manage_virtual_display(op=create) on non-Android host (fail-closed keyguard locked + default allow_lockscreen_vd=false)
        // MUST return LOCKSCREEN_VD_DISABLED with clear user instructions!
        let vd_create_locked_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 211,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "create" }
            }
        })
        .to_string();
        let vd_create_locked_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                vd_create_locked_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let vd_create_locked_txt = String::from_utf8(
            vd_create_locked_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            vd_create_locked_txt.contains("LOCKSCREEN_VD_DISABLED")
                && vd_create_locked_txt.contains("棱镜")
                && vd_create_locked_txt.contains("允许锁屏后台副屏"),
            "got: {vd_create_locked_txt}"
        );

        // 6c. tap with invalid virtual display_id MUST fail with INVALID_DISPLAY_ID
        let bad_vd_tap_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 22,
            "method": "tools/call",
            "params": {
                "name": "tap",
                "arguments": { "display_id": 9, "x": 100, "y": 100 }
            }
        })
        .to_string();
        let bad_vd_tap_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                bad_vd_tap_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let bad_vd_tap_txt = String::from_utf8(
            bad_vd_tap_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            bad_vd_tap_txt.contains("INVALID_DISPLAY_ID"),
            "got: {bad_vd_tap_txt}"
        );

        // 7. consume_inbox(action=delete) MUST fail closed (ELICITATION_UNSUPPORTED) and NOT delete event
        let del_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "consume_inbox",
                "arguments": { "ids": [1], "action": "delete" }
            }
        })
        .to_string();
        let del_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            del_body.as_bytes(),
            &act_key_pem,
        );
        let del_resp = sender.send_request(del_req).await.unwrap();
        let del_text = String::from_utf8(
            del_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            del_text.contains("ELICITATION_UNSUPPORTED"),
            "got: {del_text}"
        );
        assert_eq!(state.store.stats().await.unwrap().total_events, 1);

        // 8. consume_inbox(action=mark_read) is auto-allowed without elicitation
        let mr_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "consume_inbox",
                "arguments": { "up_to_id": 1, "action": "mark_read" }
            }
        })
        .to_string();
        let mr_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            mr_body.as_bytes(),
            &act_key_pem,
        );
        let mr_resp = sender.send_request(mr_req).await.unwrap();
        let mr_text = String::from_utf8(
            mr_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(mr_text.contains("affected_count"), "got: {mr_text}");
        assert_eq!(state.store.stats().await.unwrap().unread_events, 0);

        // 8b. manage_capture_rules: Layer 1 bank blocked, capture_and_dismiss fails closed without elicitation, capture_only succeeds
        let bank_rule_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 41,
            "method": "tools/call",
            "params": {
                "name": "manage_capture_rules",
                "arguments": {
                    "op": "upsert",
                    "rule": { "package": "com.icbc", "action": "capture_only" }
                }
            }
        })
        .to_string();
        let bank_rule_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                bank_rule_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let bank_rule_txt = String::from_utf8(
            bank_rule_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(bank_rule_txt.contains("BLOCKED_SENSITIVE_CONTEXT"));

        let dismiss_rule_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 42,
            "method": "tools/call",
            "params": {
                "name": "manage_capture_rules",
                "arguments": {
                    "op": "upsert",
                    "rule": { "package": "com.tencent.mm", "title_regex": "技术群", "action": "capture_and_dismiss" }
                }
            }
        })
        .to_string();
        let dismiss_rule_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                dismiss_rule_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let dismiss_rule_txt = String::from_utf8(
            dismiss_rule_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(dismiss_rule_txt.contains("ELICITATION_UNSUPPORTED"));
        assert!(state.list_rules().is_empty());

        let safe_rule_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 43,
            "method": "tools/call",
            "params": {
                "name": "manage_capture_rules",
                "arguments": {
                    "op": "upsert",
                    "rule": { "package": "com.tencent.mm", "title_regex": "技术群", "action": "capture_only" }
                }
            }
        })
        .to_string();
        let safe_rule_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                safe_rule_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let safe_rule_txt = String::from_utf8(
            safe_rule_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(safe_rule_txt.contains("capture_only"));
        assert_eq!(state.list_rules().len(), 1);
        let created_rule_id = state.list_rules()[0].id.clone();

        // 8c. Streamlined L2: manage_capture_rules(op=delete) is a reversible L1 rule edit (NO Elicitation required!)
        let del_rule_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 44,
            "method": "tools/call",
            "params": {
                "name": "manage_capture_rules",
                "arguments": {
                    "op": "delete",
                    "rule_id": created_rule_id
                }
            }
        })
        .to_string();
        let del_rule_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                del_rule_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(del_rule_resp.status(), StatusCode::OK);
        let del_rule_txt = String::from_utf8(
            del_rule_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            del_rule_txt.contains("\\\"changed\\\": true"),
            "got: {del_rule_txt}"
        );
        assert!(state.list_rules().is_empty());

        // 9. launch_app on hard-denied bank package MUST fail with BLOCKED_SENSITIVE_CONTEXT
        let bank_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 5,
            "method": "tools/call",
            "params": {
                "name": "launch_app",
                "arguments": { "package": "com.chinamworld.bocmbci" }
            }
        })
        .to_string();
        let bank_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            bank_body.as_bytes(),
            &act_key_pem,
        );
        let bank_resp = sender.send_request(bank_req).await.unwrap();
        let bank_text = String::from_utf8(
            bank_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            bank_text.contains("BLOCKED_SENSITIVE_CONTEXT"),
            "got: {bank_text}"
        );

        // 10. Kill-switch act_paused blocks launch_app even for benign package
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        let paused_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 6,
            "method": "tools/call",
            "params": {
                "name": "launch_app",
                "arguments": { "package": "com.android.settings" }
            }
        })
        .to_string();
        let paused_req = signed_post(
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            paused_body.as_bytes(),
            &act_key_pem,
        );
        let paused_resp = sender.send_request(paused_req).await.unwrap();
        let paused_text = String::from_utf8(
            paused_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            paused_text.contains("ACT_PAUSED_BY_USER"),
            "got: {paused_text}"
        );

        // 11. Kill-switch act_paused also blocks manage_virtual_display
        let paused_vd_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "create", "width": 1080, "height": 2340, "dpi": 440 }
            }
        })
        .to_string();
        let paused_vd_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                paused_vd_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let paused_vd_txt = String::from_utf8(
            paused_vd_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            paused_vd_txt.contains("ACT_PAUSED_BY_USER"),
            "got: {paused_vd_txt}"
        );

        // 12. Phase 3C: legacy GET /internal/vd/.../frame removed (404),
        //     human-priority yield & per-VD lock enforced on /mcp/act,
        //     and POST /internal/vd/{pause,resume} channel-bound ML-DSA-87 signed!
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });

        // 12a. Legacy HTTP frame routes return 404 even for client-act
        for removed_uri in [
            "https://cas.phone-mcp.internal/internal/vd/active/frame",
            "https://cas.phone-mcp.internal/internal/vd/3/frame",
        ] {
            let resp = sender
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri(removed_uri)
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        // Seed 2 VDs in pool
        let wgen = state.android.worker_generation();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 3,
                name: "qq".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("com.tencent.mobileqq".into()),
                app_label: Some("QQ".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 4,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("tv.danmaku.bili".into()),
                app_label: Some("哔哩哔哩".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();

        // 12b. Human-priority 5s yield on VD 3 blocks tap & destroy on VD 3 with HUMAN_ACTIVE_YIELD
        assert!(state.record_human_input(3).unwrap());
        let yield_tap_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 120,
            "method": "tools/call",
            "params": {
                "name": "tap",
                "arguments": { "display_id": 3, "x": 100, "y": 100 }
            }
        })
        .to_string();
        let yield_tap_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                yield_tap_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let yield_tap_txt = String::from_utf8(
            yield_tap_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            yield_tap_txt.contains("HUMAN_ACTIVE_YIELD")
                && yield_tap_txt.contains("retry_after_ms=")
                && yield_tap_txt.contains("get_screen_tree"),
            "got: {yield_tap_txt}"
        );

        let yield_destroy_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 121,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "destroy", "display_id": 3 }
            }
        })
        .to_string();
        let yield_destroy_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                yield_destroy_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let yield_destroy_txt = String::from_utf8(
            yield_destroy_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            yield_destroy_txt.contains("HUMAN_ACTIVE_YIELD"),
            "got: {yield_destroy_txt}"
        );

        // 12c. Release yield + lock VD 3 -> blocks VD 3 with VD_HUMAN_LOCKED while sibling VD 4 remains unblocked
        assert!(state.release_human_yield(3).unwrap());
        assert!(state.set_vd_human_lock(3, true).unwrap());
        let lock_tap_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 122,
            "method": "tools/call",
            "params": {
                "name": "tap",
                "arguments": { "display_id": 3, "x": 100, "y": 100 }
            }
        })
        .to_string();
        let lock_tap_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                lock_tap_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let lock_tap_txt = String::from_utf8(
            lock_tap_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            lock_tap_txt.contains("VD_HUMAN_LOCKED"),
            "got: {lock_tap_txt}"
        );

        // manage_virtual_display(op=destroy, display_id=4) succeeds while VD 3 is locked!
        let destroy_vd4_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 123,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "destroy", "display_id": 4 }
            }
        })
        .to_string();
        let destroy_vd4_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                destroy_vd4_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(destroy_vd4_resp.status(), StatusCode::OK);
        let destroy_vd4_txt = String::from_utf8(
            destroy_vd4_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            destroy_vd4_txt.contains("\\\"changed\\\": true"),
            "got: {destroy_vd4_txt}"
        );
        assert_eq!(state.active_vd_ids(), vec![3]);

        // Re-destroying already-destroyed VD 4 reports ExplicitDestroy tombstone cleanly
        let redestroy_vd4_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 124,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "destroy", "display_id": 4 }
            }
        })
        .to_string();
        let redestroy_vd4_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                redestroy_vd4_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let redestroy_vd4_txt = String::from_utf8(
            redestroy_vd4_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            redestroy_vd4_txt.contains("INVALID_DISPLAY_ID")
                && redestroy_vd4_txt.contains("was previously destroyed"),
            "got: {redestroy_vd4_txt}"
        );

        // Re-seed VD 4 so pause tears down 2 VDs even when VD 3 is human_locked!
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 4,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("tv.danmaku.bili".into()),
                app_label: Some("哔哩哔哩".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();

        // 12d. Unsigned privileged viewer commands must fail.
        for ep in [
            "https://cas.phone-mcp.internal/internal/vd/reopen",
            "https://cas.phone-mcp.internal/internal/vd/pause",
            "https://cas.phone-mcp.internal/internal/vd/resume",
        ] {
            let bad = sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri(ep)
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(bad.status(), StatusCode::UNAUTHORIZED);
        }
        assert!(!state.kill_switch().act_paused);
        assert_eq!(state.active_vd_ids().len(), 2);

        for (body, status) in [
            (
                r#"{"display_id":3,"closed_at_ms":123}"#,
                StatusCode::NOT_FOUND,
            ),
            (
                r#"{"display_id":3,"closed_at_ms":123,"package":"pkg"}"#,
                StatusCode::BAD_REQUEST,
            ),
        ] {
            let req = signed_post(
                "https://cas.phone-mcp.internal/internal/vd/reopen",
                "",
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                body.as_bytes(),
                &act_key_pem,
            );
            assert_eq!(sender.send_request(req).await.unwrap().status(), status);
        }

        // 12e. POST /internal/vd/pause with valid channel-bound ML-DSA-87 signature -> 200 OK, sets act_paused=true & destroys all VDs
        let sample_vd = state.active_vd(4).unwrap();
        let pause_uri = "https://cas.phone-mcp.internal/internal/vd/pause";
        let ok_pause_req = signed_post(
            pause_uri,
            "",
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            b"",
            &act_key_pem,
        );
        let ok_pause_resp = sender.send_request(ok_pause_req).await.unwrap();
        assert_eq!(ok_pause_resp.status(), StatusCode::OK);
        let ok_pause_txt = String::from_utf8(
            ok_pause_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        let pause_json: serde_json::Value = serde_json::from_str(&ok_pause_txt).unwrap();
        assert_eq!(pause_json["ok"], true);
        assert_eq!(pause_json["act_paused"], true);
        assert_eq!(pause_json["destroyed_count"], 2);
        assert!(state.kill_switch().act_paused);
        assert!(state.active_vd_ids().is_empty());

        // A signed pause must also freeze remote inbox and rule changes.
        state
            .store
            .insert_event(
                NewEvent::builder()
                    .source(EventSource::ManualNote)
                    .package("manual".into())
                    .app_label("Local Note".into())
                    .conv_key("manual:inbox".into())
                    .title("Fixture".into())
                    .sender("self".into())
                    .text("Unconsumed at pause".into())
                    .posted_at_ms(now_epoch_ms())
                    .captured_at_ms(now_epoch_ms())
                    .build(),
            )
            .await
            .unwrap();
        let before_rules = state.list_rules();
        let before_unread = state.store.stats().await.unwrap().unread_events;
        let mut denied = Vec::new();
        for (id, request) in [(724, &mr_body), (725, &safe_rule_body)] {
            let mut call: serde_json::Value = serde_json::from_str(request).unwrap();
            call["id"] = serde_json::json!(id);
            if id == 724 {
                call["params"]["arguments"]["up_to_id"] = serde_json::json!(i64::MAX);
            }
            let req = signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                call.to_string().as_bytes(),
                &act_key_pem,
            );
            let resp = sender.send_request(req).await.unwrap();
            let forbidden = resp.status() == StatusCode::FORBIDDEN;
            let bytes = resp.into_body().collect().await.unwrap().to_bytes();
            denied
                .push(forbidden || String::from_utf8_lossy(&bytes).contains("ACT_PAUSED_BY_USER"));
        }
        let after = (
            state.store.stats().await.unwrap().unread_events,
            state.list_rules().len(),
        );
        assert_eq!(
            (denied, after),
            (vec![true, true], (before_unread, before_rules.len())),
            "denial flags, unread count, rule count while paused"
        );
        assert_eq!(state.list_rules(), before_rules);

        // 12f. POST /internal/vd/resume MUST succeed while act_paused=true -> 200 OK, sets act_paused=false!
        let resume_uri = "https://cas.phone-mcp.internal/internal/vd/resume";
        let ok_resume_req = signed_post(
            resume_uri,
            "",
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            b"",
            &act_key_pem,
        );
        let ok_resume_resp = sender.send_request(ok_resume_req).await.unwrap();
        assert_eq!(ok_resume_resp.status(), StatusCode::OK);
        let ok_resume_txt = String::from_utf8(
            ok_resume_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        let resume_json: serde_json::Value = serde_json::from_str(&ok_resume_txt).unwrap();
        assert_eq!(resume_json["ok"], true);
        assert_eq!(resume_json["act_paused"], false);
        assert!(!state.kill_switch().act_paused);

        // 12g. After emergency pause+resume, targeting VD 3 surfaces VD_CLOSED_BY_PAUSE tombstone
        //      on BOTH actuation (tap) AND manage_virtual_display(destroy)!
        for (req_id, tool_name, args) in [
            (
                130,
                "tap",
                serde_json::json!({ "display_id": 3, "x": 100, "y": 100 }),
            ),
            (
                131,
                "manage_virtual_display",
                serde_json::json!({ "op": "destroy", "display_id": 3 }),
            ),
        ] {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": { "name": tool_name, "arguments": args }
            })
            .to_string();
            let resp = sender
                .send_request(signed_post(
                    act_uri,
                    &sid,
                    now_ts(),
                    &generate_act_nonce().unwrap(),
                    &cli_exporter,
                    body.as_bytes(),
                    &act_key_pem,
                ))
                .await
                .unwrap();
            let txt = String::from_utf8(
                resp.into_body()
                    .collect()
                    .await
                    .unwrap()
                    .to_bytes()
                    .to_vec(),
            )
            .unwrap();
            assert!(
                txt.contains("VD_CLOSED_BY_PAUSE") && txt.contains("'qq'"),
                "expected VD_CLOSED_BY_PAUSE for {tool_name}, got: {txt}"
            );
        }

        // 13. Exercise the signed batch path with only the Android window
        // probe and key sink replaced. Keep all HTTP, approval and VD checks.
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                display_id: 8,
                created_seq: 0,
                ..sample_vd
            })
            .unwrap();
        *state.test_vd_input_log.lock() = Some(Vec::new());
        *state.test_window_states.lock() = Some(std::collections::HashMap::from([(
            8,
            crate::gate::DeviceWindowState {
                display_id: 8,
                screen_on: true,
                locked: false,
                ce_unlocked: true,
                foreground_pkg: "tv.danmaku.bili".into(),
                foreground_activity: "tv.danmaku.bili/.Main".into(),
                visible_windows: vec![],
                flag_secure: false,
            },
        )]));
        let mut call = async |id: u32, name: &str, arguments: serde_json::Value| {
            let body = serde_json::json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}
            });
            let request = signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                body.to_string().as_bytes(),
                &act_key_pem,
            );
            let response = sender.send_request(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let mut body = response.into_body();
            let reply =
                read_next_sse_json(&mut body, &mut String::new(), Duration::from_secs(3)).await;
            assert_eq!(reply["id"], id);
            reply
        };
        let steps = |settle_ms: u32| {
            serde_json::json!({
                "display_id":8, "expected_package":"tv.danmaku.bili",
                "steps":[{"op":"press_key","key":"delete","settle_ms":settle_ms},
                         {"op":"press_key","key":"back"}]
            })
        };
        let done = call(140, "batch", steps(0)).await;
        assert_eq!(done["result"]["isError"], false);
        assert_eq!(done["result"]["structuredContent"]["completed"], 2);
        assert_eq!(
            *state.test_vd_input_log.lock(),
            Some(vec![(8, "key:67".into()), (8, "key:4".into())])
        );

        let after_key = async |count: usize| {
            tokio::time::timeout(Duration::from_secs(2), async {
                while state.test_vd_input_log.lock().as_ref().unwrap().len() < count {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        };
        let (paused, ()) = tokio::join!(call(141, "batch", steps(500)), async {
            after_key(3).await;
            state.set_kill_switch(KillSwitch {
                act_paused: true,
                ..Default::default()
            });
        });
        assert_eq!(paused["result"]["isError"], true);
        let cursor = &paused["result"]["structuredContent"];
        assert_eq!(cursor["completed"], 1);
        assert_eq!(cursor["stopped_at"], 2);
        assert_eq!(cursor["reason"], "ACT_PAUSED_BY_USER");
        assert_eq!(cursor["uncertain"], false);
        state.set_kill_switch(KillSwitch::default());
        let (moved, ()) = tokio::join!(call(142, "batch", steps(300)), async {
            after_key(4).await;
            state
                .handle_shell_event(crate::android::ShellHelperEvent::VdTaskHandoff {
                    display_id: 8,
                    task_id: 9,
                    new_display_id: 0,
                })
                .await;
        });
        let cursor = &moved["result"]["structuredContent"];
        assert_eq!(cursor["completed"], 1);
        assert_eq!(cursor["reason"], "VD_HANDED_OFF_TO_USER");
        assert_eq!(cursor["can_resume"], false);
        assert_eq!(state.test_vd_input_log.lock().as_ref().unwrap().len(), 4);
        let status = call(
            143,
            "handoff",
            serde_json::json!({"op":"status","display_id":8}),
        )
        .await;
        let status = &status["result"]["structuredContent"];
        assert_eq!(status["status"], "on_phone");
        assert_eq!(status["can_reopen"], true);
        assert!(status["closed_at_ms"].is_i64());
        assert!(state.active_vd_ids().is_empty());

        drop(sender);
        drv_h.abort();
        srv.abort();
        cancel.cancel();
        state.store.shutdown();
    }

    #[test]
    fn shell_provider_accepts_only_a_complete_secret() {
        let secret = "a0".repeat(32);
        let raw = format!("Result: Bundle[{{secret={secret}, version=1}}]");
        assert_eq!(*provider_secret(raw.as_bytes()).unwrap(), secret);
        assert!(provider_secret(format!("secret={secret}a").as_bytes()).is_err());
        assert!(provider_secret(format!("other_secret={secret}").as_bytes()).is_err());
        assert!(provider_secret(b"Result: Bundle[{}]").is_err());
    }

    #[test]
    fn decodes_noroot_secret_in_hex_and_base64() {
        let key = [0xABu8; 32];
        let hex_str = hex_encode(&key);
        assert_eq!(*decode_noroot_secret_bytes(&hex_str).unwrap(), key);

        let b64_std = base64::engine::general_purpose::STANDARD.encode(key);
        assert_eq!(*decode_noroot_secret_bytes(&b64_std).unwrap(), key);

        let b64_nopad = base64::engine::general_purpose::STANDARD_NO_PAD.encode(key);
        assert_eq!(*decode_noroot_secret_bytes(&b64_nopad).unwrap(), key);

        assert!(decode_noroot_secret_bytes("").is_err());
        assert!(decode_noroot_secret_bytes("deadbeef").is_err());
        assert!(decode_noroot_secret_bytes("not-valid-secret!!!").is_err());
    }

    /// Read the next `data: {...}` JSON object from a live HTTP/2 SSE `Incoming` stream with timeout.
    async fn read_next_sse_json(
        body: &mut Incoming,
        buf: &mut String,
        timeout: Duration,
    ) -> serde_json::Value {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            while let Some(pos) = buf.find('\n') {
                let line = buf[..pos].trim_end_matches('\r').to_string();
                buf.drain(..=pos);
                if let Some(data) = line.strip_prefix("data:") {
                    let payload = data.trim();
                    if !payload.is_empty()
                        && let Ok(val) = serde_json::from_str::<serde_json::Value>(payload)
                    {
                        return val;
                    }
                }
            }
            let frame_opt = tokio::time::timeout_at(deadline, body.frame())
                .await
                .expect("timed out waiting for SSE event");
            let frame = frame_opt
                .expect("SSE stream closed unexpectedly")
                .expect("SSE frame read error");
            if let Ok(bytes) = frame.into_data() {
                buf.push_str(&String::from_utf8_lossy(&bytes));
            }
        }
    }

    #[tokio::test]
    async fn end_to_end_act_sse_vd_state_broadcast_and_create_package_conflict_precheck() {
        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();

        let ca = generate_root_ca("Test SSE VD State CA", 365).unwrap();
        let (srv_key_pem, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into(), "localhost".into()],
        )
        .unwrap();
        let (srv_cert_pem, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (act_cert_pem, act_key_pem, act_fp_hex) = issue_client_cert(
            "mac-act-sse",
            ClientRole::Act,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_or_update("mac-act-sse", &act_fp_hex, ClientRole::Act);

        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x89u8; 32]),
            vec![],
        )
        .unwrap();

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let act_cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            act_cert_pem.as_bytes(),
            act_key_pem.as_bytes(),
            parse_sha384_hex(&srv_fp_hex).unwrap(),
        )
        .unwrap();

        let cancel = CancellationToken::new();
        let app = build_dual_mcp_router(
            state.clone(),
            None,
            vec![
                "cas.phone-mcp.internal".into(),
                "localhost".into(),
                "127.0.0.1".into(),
            ],
            &cancel,
        );
        let act_guard = ActAuthGuard::new(600.0, 60.0);
        let acceptor = TlsAcceptor::from(srv_cfg);

        let (srv_io, cli_io) = tokio::io::duplex(512 * 1024);
        let acc = acceptor.clone();
        let al = allowlist.clone();
        let router = app.clone();
        let st = state.clone();
        let guard = act_guard.clone();
        let srv = tokio::spawn(async move {
            let tls = acc.accept(srv_io).await.unwrap();
            let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
            let svc = tower::service_fn(move |req: Request<Incoming>| {
                dispatch_authed_http(
                    req,
                    router.clone(),
                    st.clone(),
                    auth.clone(),
                    guard.clone(),
                    ConnectionPermit::new(CancellationToken::new(), None),
                )
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                .await;
        });

        let cli_tls = TlsConnector::from(act_cli_cfg.clone())
            .connect(
                ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                cli_io,
            )
            .await
            .unwrap();
        let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
        let (mut sender, drv) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                .await
                .unwrap();
        let drv_h = tokio::spawn(async move {
            let _ = drv.await;
        });

        let now_ts = || {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64
        };
        let act_uri = "https://cas.phone-mcp.internal/mcp/act";

        // 1. Initialize & notifications/initialized (registers /mcp/act peer via on_initialized)
        let init_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-sse-proxy", "version": "0.1.0" }
            }
        })
        .to_string();
        let init_resp = sender
            .send_request(signed_post(
                act_uri,
                "",
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                init_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(init_resp.status(), StatusCode::OK);
        let sid = init_resp
            .headers()
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = init_resp.into_body().collect().await.unwrap();

        let notif_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert!(notif_resp.status().is_success());
        let _ = notif_resp.into_body().collect().await.unwrap();

        // 2. Open signed GET /mcp/act standalone SSE stream
        let sse_nonce = generate_act_nonce().unwrap();
        let sse_ts = now_ts();
        let sse_transcript = build_act_transcript(
            "GET",
            "/mcp/act",
            "",
            &sid,
            sse_ts,
            &sse_nonce,
            &cli_exporter,
            &sha384(b""),
        );
        let sse_sig = sign_act_request(&act_key_pem, &sse_transcript).unwrap();
        let sse_req = Request::builder()
            .method("GET")
            .uri(act_uri)
            .header("accept", "text/event-stream")
            .header("mcp-session-id", &sid)
            .header(HEADER_ACT_TS, sse_ts.to_string())
            .header(HEADER_ACT_NONCE, sse_nonce)
            .header(HEADER_ACT_SIG, sse_sig)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let sse_resp = sender.send_request(sse_req).await.unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let mut sse_body = sse_resp.into_body();
        let mut sse_buf = String::new();

        // 3. Create empty VD 84 -> SSE broadcasts phone_mcp.vd_state with foreground_pkg=null
        let wgen = state.android.worker_generation();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 84,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: None,
                app_label: None,
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        state.notify_vd_state_changed().await;

        let ev_created =
            read_next_sse_json(&mut sse_body, &mut sse_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_created["method"], "notifications/message");
        assert_eq!(ev_created["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(ev_created["params"]["level"], "info");
        assert_eq!(ev_created["params"]["data"]["act_paused"], false);
        assert_eq!(
            ev_created["params"]["data"]["active_displays"][0]["display_id"],
            84
        );
        assert!(ev_created["params"]["data"]["active_displays"][0]["foreground_pkg"].is_null());

        // 4. VdAppReady fires for VD 84 -> SSE immediately pushes foreground_pkg="tv.danmaku.bili"
        state
            .handle_shell_event(crate::android::ShellHelperEvent::VdAppReady {
                display_id: 84,
                package: "tv.danmaku.bili".into(),
            })
            .await;
        let ev_ready =
            read_next_sse_json(&mut sse_body, &mut sse_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_ready["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(
            ev_ready["params"]["data"]["active_displays"][0]["foreground_pkg"],
            "tv.danmaku.bili"
        );
        assert_eq!(ev_ready["params"]["data"]["preview_open_seq"], 0);
        assert!(ev_ready["params"]["data"]["preview_focus_display_id"].is_null());

        // 4b. Phone-triggered open_desktop_preview bumps preview_open_seq & broadcasts on /mcp/act SSE!
        assert_eq!(
            state.request_desktop_preview(Some(84)).unwrap(),
            (1, Some(84))
        );
        state.notify_vd_state_changed().await;
        let ev_preview =
            read_next_sse_json(&mut sse_body, &mut sse_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_preview["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(ev_preview["params"]["data"]["preview_open_seq"], 1);
        assert_eq!(ev_preview["params"]["data"]["preview_focus_display_id"], 84);

        // 5. manage_virtual_display(op=create, package=...) pre-checks Layer 1 & VD_APP_CONFLICT
        //    BEFORE creating any VD (zero orphan VDs!)
        let conflict_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": {
                    "op": "create",
                    "name": "second_bili",
                    "package": "tv.danmaku.bili"
                }
            }
        })
        .to_string();
        let conflict_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                conflict_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let conflict_txt = String::from_utf8(
            conflict_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            conflict_txt.contains("VD_APP_CONFLICT"),
            "expected VD_APP_CONFLICT before VD create, got: {conflict_txt}"
        );
        assert_eq!(state.active_vd_ids(), vec![84]);

        let bank_vd_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": {
                    "op": "create",
                    "name": "bank_vd",
                    "package": "com.chinamworld.bocmbci"
                }
            }
        })
        .to_string();
        let bank_vd_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                bank_vd_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        let bank_vd_txt = String::from_utf8(
            bank_vd_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            bank_vd_txt.contains("BLOCKED_SENSITIVE_CONTEXT"),
            "expected BLOCKED_SENSITIVE_CONTEXT before VD create, got: {bank_vd_txt}"
        );
        assert_eq!(state.active_vd_ids(), vec![84]);

        // 6. VdTaskHandoff tears down VD 84 -> SSE immediately broadcasts empty active_displays!
        state
            .handle_shell_event(crate::android::ShellHelperEvent::VdTaskHandoff {
                display_id: 84,
                task_id: 404,
                new_display_id: 0,
            })
            .await;
        let ev_handoff =
            read_next_sse_json(&mut sse_body, &mut sse_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_handoff["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(
            ev_handoff["params"]["data"]["active_displays"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // 7. Re-seed VD 85 and destroy via MCP manage_virtual_display(destroy) -> SSE broadcasts empty!
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 85,
                name: "settings".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        let destroy_body = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "manage_virtual_display",
                "arguments": { "op": "destroy", "display_id": 85 }
            }
        })
        .to_string();
        let destroy_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                destroy_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(destroy_resp.status(), StatusCode::OK);
        let _ = destroy_resp.into_body().collect().await.unwrap();

        let ev_destroyed =
            read_next_sse_json(&mut sse_body, &mut sse_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_destroyed["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(
            ev_destroyed["params"]["data"]["active_displays"]
                .as_array()
                .unwrap()
                .len(),
            0
        );

        // 8. Re-seed VD 86, connect a BRAND-NEW session -> on_initialized pushes initial phone_mcp.vd_state!
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 86,
                name: "reconn".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: false,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        let init2_resp = sender
            .send_request(signed_post(
                act_uri,
                "",
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                init_body.as_bytes(),
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert_eq!(init2_resp.status(), StatusCode::OK);
        let sid2 = init2_resp
            .headers()
            .get("mcp-session-id")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string();
        let _ = init2_resp.into_body().collect().await.unwrap();
        let notif2_resp = sender
            .send_request(signed_post(
                act_uri,
                &sid2,
                now_ts(),
                &generate_act_nonce().unwrap(),
                &cli_exporter,
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
                &act_key_pem,
            ))
            .await
            .unwrap();
        assert!(notif2_resp.status().is_success());
        let _ = notif2_resp.into_body().collect().await.unwrap();

        let sse2_nonce = generate_act_nonce().unwrap();
        let sse2_ts = now_ts();
        let sse2_transcript = build_act_transcript(
            "GET",
            "/mcp/act",
            "",
            &sid2,
            sse2_ts,
            &sse2_nonce,
            &cli_exporter,
            &sha384(b""),
        );
        let sse2_sig = sign_act_request(&act_key_pem, &sse2_transcript).unwrap();
        let sse2_req = Request::builder()
            .method("GET")
            .uri(act_uri)
            .header("accept", "text/event-stream")
            .header("mcp-session-id", &sid2)
            .header(HEADER_ACT_TS, sse2_ts.to_string())
            .header(HEADER_ACT_NONCE, sse2_nonce)
            .header(HEADER_ACT_SIG, sse2_sig)
            .body(Full::new(Bytes::new()))
            .unwrap();
        let sse2_resp = sender.send_request(sse2_req).await.unwrap();
        assert_eq!(sse2_resp.status(), StatusCode::OK);
        let mut sse2_body = sse2_resp.into_body();
        let mut sse2_buf = String::new();
        let ev_init_push =
            read_next_sse_json(&mut sse2_body, &mut sse2_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_init_push["params"]["logger"], "phone_mcp.vd_state");
        assert_eq!(
            ev_init_push["params"]["data"]["active_displays"][0]["display_id"],
            86
        );

        drop(sse2_body);
        drop(sse_body);
        drop(sender);
        drv_h.abort();
        srv.abort();
        cancel.cancel();
        state.store.shutdown();
    }

    #[tokio::test]
    async fn end_to_end_internal_vd_events_stream_and_input_security_and_cleanup() {
        use std::collections::{HashMap, VecDeque};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let dir = tempdir().unwrap();
        let paths = ModePaths::for_mode(RuntimeMode::Shell, Some(dir.path()));
        paths.ensure_dirs().unwrap();

        let ca = generate_root_ca("Test Phase4B Internal VD CA", 365).unwrap();
        let (srv_key_pem, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into(), "localhost".into()],
        )
        .unwrap();
        let (srv_cert_pem, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (ro_cert_pem, ro_key_pem, ro_fp_hex) = issue_client_cert(
            "mac-ro-p4",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();
        let (act_cert_pem, act_key_pem, act_fp_hex) = issue_client_cert(
            "mac-act-p4",
            ClientRole::Act,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_or_update("mac-ro-p4", &ro_fp_hex, ClientRole::Readonly);
        allowlist.add_or_update("mac-act-p4", &act_fp_hex, ClientRole::Act);

        let state = DaemonState::new(
            RuntimeMode::Shell,
            paths,
            DaemonConfig::default(),
            Zeroizing::new([0x91u8; 32]),
            vec![],
        )
        .unwrap();
        *state.test_vd_input_log.lock() = Some(Vec::new());
        *state.test_destroy_log.lock() = Some(Vec::new());
        *state.test_stream_stop_log.lock() = Some(Vec::new());
        *state.test_relaunch_log.lock() = Some(Vec::new());

        let clean_vd_win =
            |did: u32, pkg: &str, flag_secure: bool| crate::gate::DeviceWindowState {
                display_id: did,
                screen_on: false,
                locked: true,
                ce_unlocked: true,
                foreground_pkg: pkg.into(),
                foreground_activity: format!("{pkg}/.MainActivity"),
                visible_windows: vec![crate::gate::VisibleWindow {
                    display_id: did,
                    title: format!("{pkg}/.MainActivity"),
                    package: pkg.into(),
                    is_on_screen: true,
                    flag_secure,
                }],
                flag_secure,
            };

        // Enable allow_lockscreen_vd so lockscreen-OFF VD streaming/input passes gate cleanly
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        let wgen = state.android.worker_generation();
        // Seed a valid cached PNG icon on VD 84 to verify GET /internal/vd/84/icon (200/403/404)
        let mut sample_icon_png = Vec::new();
        image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            8,
            8,
            image::Rgba([0, 200, 255, 255]),
        ))
        .write_to(
            &mut std::io::Cursor::new(&mut sample_icon_png),
            image::ImageFormat::Png,
        )
        .unwrap();
        let sample_icon_b64 = base64::engine::general_purpose::STANDARD.encode(&sample_icon_png);

        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 84,
                name: "settings".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: true,
                foreground_pkg: Some("com.android.settings".into()),
                app_label: Some("Settings".into()),
                icon_sha256: Some("sha_settings_01".into()),
                icon_png_b64: Some(sample_icon_b64),
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();
        state
            .insert_vd_entry(crate::state::ManagedVdEntry {
                owner: None,
                display_id: 85,
                name: "bili".into(),
                width: 1080,
                height: 2340,
                dpi: 440,
                allow_lockscreen_vd: true,
                foreground_pkg: Some("tv.danmaku.bili".into()),
                app_label: Some("哔哩哔哩".into()),
                icon_sha256: None,
                icon_png_b64: None,
                input: Default::default(),
                human_yield_until_ms: 0,
                human_locked: false,
                app_exited: false,
                app_epoch: 0,
                last_used_ms: now_epoch_ms(),
                worker_gen: wgen,
                created_seq: 0,
            })
            .unwrap();

        let mut win_map = HashMap::new();
        win_map.insert(0, clean_vd_win(0, "com.android.systemui", false));
        win_map.insert(84, clean_vd_win(84, "com.android.settings", false));
        win_map.insert(85, clean_vd_win(85, "tv.danmaku.bili", false));
        *state.test_window_states.lock() = Some(win_map);

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let srv_pin = parse_sha384_hex(&srv_fp_hex).unwrap();
        let ro_cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            ro_cert_pem.as_bytes(),
            ro_key_pem.as_bytes(),
            srv_pin,
        )
        .unwrap();
        let act_cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            act_cert_pem.as_bytes(),
            act_key_pem.as_bytes(),
            srv_pin,
        )
        .unwrap();

        let cancel = CancellationToken::new();
        let app = build_dual_mcp_router(
            state.clone(),
            None,
            vec!["cas.phone-mcp.internal".into(), "localhost".into()],
            &cancel,
        );
        let act_guard = ActAuthGuard::new(600.0, 60.0);
        let acceptor = TlsAcceptor::from(srv_cfg);

        // --- A. ClientRole::Readonly MUST get 403 Forbidden on ALL 3 new internal VD endpoints ---
        {
            let (srv_io, cli_io) = tokio::io::duplex(256 * 1024);
            let acc = acceptor.clone();
            let al = allowlist.clone();
            let router = app.clone();
            let st = state.clone();
            let guard = act_guard.clone();
            let srv = tokio::spawn(async move {
                let tls = acc.accept(srv_io).await.unwrap();
                let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
                let svc = tower::service_fn(move |req: Request<Incoming>| {
                    dispatch_authed_http(
                        req,
                        router.clone(),
                        st.clone(),
                        auth.clone(),
                        guard.clone(),
                        ConnectionPermit::new(CancellationToken::new(), None),
                    )
                });
                let _ = AutoServerBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                    .await;
            });

            let cli_tls = TlsConnector::from(ro_cli_cfg)
                .connect(
                    ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                    cli_io,
                )
                .await
                .unwrap();
            let (mut sender, drv) =
                hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                    .await
                    .unwrap();
            let drv_h = tokio::spawn(async move {
                let _ = drv.await;
            });

            for (method, uri, body) in [
                (
                    "GET",
                    "https://cas.phone-mcp.internal/internal/vd/events",
                    "",
                ),
                (
                    "GET",
                    "https://cas.phone-mcp.internal/internal/vd/84/stream",
                    "",
                ),
                (
                    "GET",
                    "https://cas.phone-mcp.internal/internal/vd/0/stream",
                    "",
                ),
                (
                    "GET",
                    "https://cas.phone-mcp.internal/internal/vd/84/icon",
                    "",
                ),
                (
                    "POST",
                    "https://cas.phone-mcp.internal/internal/vd/84/input",
                    r#"{"action":"key","keycode":4}"#,
                ),
            ] {
                let req = Request::builder()
                    .method(method)
                    .uri(uri)
                    .body(Full::new(Bytes::from(body)))
                    .unwrap();
                let resp = sender.send_request(req).await.unwrap();
                assert_eq!(
                    resp.status(),
                    StatusCode::FORBIDDEN,
                    "readonly cert must get 403 on {method} {uri}"
                );
            }
            drv_h.abort();
            srv.abort();
        }

        // --- B. ClientRole::Act full E2E: /events SSE + /input (all actions, allowlist, yield, gates) + /stream PMV1 ---
        let (srv_io, cli_io) = tokio::io::duplex(512 * 1024);
        let acc = acceptor.clone();
        let al = allowlist.clone();
        let router = app.clone();
        let st = state.clone();
        let guard = act_guard.clone();
        let srv = tokio::spawn(async move {
            let tls = acc.accept(srv_io).await.unwrap();
            let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
            let svc = tower::service_fn(move |req: Request<Incoming>| {
                dispatch_authed_http(
                    req,
                    router.clone(),
                    st.clone(),
                    auth.clone(),
                    guard.clone(),
                    ConnectionPermit::new(CancellationToken::new(), None),
                )
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                .await;
        });

        let cli_tls = TlsConnector::from(act_cli_cfg)
            .connect(
                ServerName::try_from("cas.phone-mcp.internal").unwrap(),
                cli_io,
            )
            .await
            .unwrap();
        let (mut sender, drv) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(cli_tls))
                .await
                .unwrap();
        let drv_h = tokio::spawn(async move {
            let _ = drv.await;
        });

        // 1. GET /internal/vd/events receives immediate initial snapshot with screen_on/locked/active_displays
        let ev_resp = sender
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("https://cas.phone-mcp.internal/internal/vd/events")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ev_resp.status(), StatusCode::OK);
        let mut ev_body = ev_resp.into_body();
        let mut ev_buf = String::new();
        let ev_init = read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_init["act_paused"], false);
        assert_eq!(ev_init["allow_lockscreen_vd"], true);
        assert_eq!(ev_init["screen_on"], false);
        assert_eq!(ev_init["locked"], true);
        assert_eq!(ev_init["preview_open_seq"], 0);
        assert!(ev_init["preview_focus_display_id"].is_null());
        assert_eq!(ev_init["active_displays"].as_array().unwrap().len(), 2);

        // 1b. GET /internal/vd/{id}/icon: 200 PNG on VD 84, 404 when no icon (VD 85) or inactive (999), 405 on POST
        let icon_ok = sender
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("https://cas.phone-mcp.internal/internal/vd/84/icon")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(icon_ok.status(), StatusCode::OK);
        assert_eq!(
            icon_ok.headers().get(http::header::CONTENT_TYPE).unwrap(),
            "image/png"
        );
        let icon_bytes = icon_ok.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&icon_bytes[..], &sample_icon_png[..]);

        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri("https://cas.phone-mcp.internal/internal/vd/85/icon")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri("https://cas.phone-mcp.internal/internal/vd/999/icon")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/icon")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );

        // 2. POST /internal/vd/84/input: touch, scroll, allowlisted key, commit_text trigger HUMAN_ACTIVE_YIELD
        //    and clear ONLY VD 84 snapshots (preserving VD 85)!
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s84_in".into(),
            1000,
            84,
            "com.android.settings".into(),
            1080,
            2340,
            vec![],
        ));
        state.snapshots.insert(crate::screen_tree::make_snapshot(
            "s85_in".into(),
            1000,
            85,
            "tv.danmaku.bili".into(),
            1080,
            2340,
            vec![],
        ));

        for payload in [
            r#"{"action":"touch","phase":"down","x":540.0,"y":900.0}"#,
            r#"{"action":"touch","phase":"move","x":545.0,"y":910.0}"#,
            r#"{"action":"scroll","x":540.0,"y":900.0,"dx":0.0,"dy":-3.0}"#,
            r#"{"action":"key","keycode":4}"#,
            r#"{"action":"key","keycode":123}"#,
            r#"{"action":"commit_text","text":"你好世界"}"#,
        ] {
            let resp = sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/input")
                        .header("content-type", "application/json")
                        .body(Full::new(Bytes::from(payload)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "failed payload: {payload}");
        }
        assert!(state.snapshots.latest_for_display(84).is_none());
        assert!(state.snapshots.latest_for_display(85).is_some());
        assert!(
            state
                .check_vd_human_control(84)
                .unwrap_err()
                .to_string()
                .contains("HUMAN_ACTIVE_YIELD")
        );
        assert!(state.check_vd_human_control(85).is_ok());
        assert_eq!(state.test_vd_input_log.lock().as_ref().unwrap().len(), 6);

        // First human input emitted a vd_state SSE update on /internal/vd/events
        let ev_yield = read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;
        assert!(
            ev_yield["active_displays"][0]["human_yield_remaining_ms"]
                .as_u64()
                .unwrap()
                > 0
        );

        // 3. Disallowed keycode (POWER=26), OOB touch, empty text, and inactive VD rejected cleanly
        for (uri, payload, expected_status) in [
            (
                "https://cas.phone-mcp.internal/internal/vd/84/input",
                r#"{"action":"key","keycode":26}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                "https://cas.phone-mcp.internal/internal/vd/84/input",
                r#"{"action":"touch","phase":"down","x":9999.0,"y":10.0}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                "https://cas.phone-mcp.internal/internal/vd/84/input",
                r#"{"action":"commit_text","text":""}"#,
                StatusCode::BAD_REQUEST,
            ),
            (
                "https://cas.phone-mcp.internal/internal/vd/999/input",
                r#"{"action":"key","keycode":4}"#,
                StatusCode::NOT_FOUND,
            ),
        ] {
            let resp = sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri(uri)
                        .body(Full::new(Bytes::from(payload)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                expected_status,
                "uri={uri} payload={payload}"
            );
        }

        // 4. set_lock toggles human_locked and pushes SSE update
        let lock_resp = sender
            .send_request(
                Request::builder()
                    .method("POST")
                    .uri("https://cas.phone-mcp.internal/internal/vd/84/input")
                    .body(Full::new(Bytes::from(
                        r#"{"action":"set_lock","locked":true}"#,
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(lock_resp.status(), StatusCode::OK);
        assert!(
            state
                .check_vd_human_control(84)
                .unwrap_err()
                .to_string()
                .contains("VD_HUMAN_LOCKED")
        );
        let ev_locked = read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_locked["active_displays"][0]["human_locked"], true);
        let unlock_resp = sender
            .send_request(
                Request::builder()
                    .method("POST")
                    .uri("https://cas.phone-mcp.internal/internal/vd/84/input")
                    .body(Full::new(Bytes::from(
                        r#"{"action":"set_lock","locked":false}"#,
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(unlock_resp.status(), StatusCode::OK);
        let _ev_unlocked =
            read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;

        // 4b. ShellHelperEvent::VdAppExited sets app_exited=true & broadcasts SSE;
        //     POST /internal/vd/85/input {"action":"relaunch"} clears app_exited & relaunches pkg,
        //     while act_paused / Layer 1 bank app / FOREGROUND_CONFLICT reject relaunch with 403!
        state
            .handle_shell_event(crate::android::ShellHelperEvent::VdAppExited { display_id: 85 })
            .await;
        assert!(state.active_vd(85).unwrap().app_exited);
        let ev_exited = read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_exited["active_displays"][1]["app_exited"], true);

        let relaunch_ok = sender
            .send_request(
                Request::builder()
                    .method("POST")
                    .uri("https://cas.phone-mcp.internal/internal/vd/85/input")
                    .body(Full::new(Bytes::from(r#"{"action":"relaunch"}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(relaunch_ok.status(), StatusCode::OK);
        assert!(!state.active_vd(85).unwrap().app_exited);
        assert_eq!(
            *state.test_relaunch_log.lock(),
            Some(vec![(85, "tv.danmaku.bili".into())])
        );
        let ev_relaunched =
            read_next_sse_json(&mut ev_body, &mut ev_buf, Duration::from_secs(3)).await;
        assert_eq!(ev_relaunched["active_displays"][1]["app_exited"], false);

        // Relaunch blocked with 403 when act_paused=true
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/85/input")
                        .body(Full::new(Bytes::from(r#"{"action":"relaunch"}"#)))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });

        // Relaunch blocked with 403 LOCKSCREEN_VD_DISABLED when locked & allow_lockscreen_vd=false!
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: false,
            vd_bubble_enabled: true,
        });
        let locked_relaunch = sender
            .send_request(
                Request::builder()
                    .method("POST")
                    .uri("https://cas.phone-mcp.internal/internal/vd/85/input")
                    .body(Full::new(Bytes::from(r#"{"action":"relaunch"}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(locked_relaunch.status(), StatusCode::FORBIDDEN);
        let locked_relaunch_body = String::from_utf8(
            locked_relaunch
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .to_vec(),
        )
        .unwrap();
        assert!(
            locked_relaunch_body.contains("LOCKSCREEN_VD_DISABLED"),
            "expected LOCKSCREEN_VD_DISABLED, got: {locked_relaunch_body}"
        );
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });

        // Relaunch blocked with 403 when target package is active on unlocked Display 0 (FOREGROUND_CONFLICT)
        state.test_window_states.lock().as_mut().unwrap().insert(
            0,
            crate::gate::DeviceWindowState {
                display_id: 0,
                screen_on: true,
                locked: false,
                ce_unlocked: true,
                foreground_pkg: "tv.danmaku.bili".into(),
                foreground_activity: "tv.danmaku.bili/.MainActivityV2".into(),
                visible_windows: vec![],
                flag_secure: false,
            },
        );
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/85/input")
                        .body(Full::new(Bytes::from(r#"{"action":"relaunch"}"#)))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        // Restore Display 0 locked state
        state
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .insert(0, clean_vd_win(0, "com.android.systemui", false));

        // 5. Sensitive app / FLAG_SECURE / act_paused block BOTH /input and /stream with 403
        state
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .insert(84, clean_vd_win(84, "com.android.settings", true)); // FLAG_SECURE!
        for (method, uri, body) in [
            (
                "GET",
                "https://cas.phone-mcp.internal/internal/vd/84/stream",
                "",
            ),
            (
                "POST",
                "https://cas.phone-mcp.internal/internal/vd/84/input",
                r#"{"action":"key","keycode":4}"#,
            ),
        ] {
            let r = sender
                .send_request(
                    Request::builder()
                        .method(method)
                        .uri(uri)
                        .body(Full::new(Bytes::from(body)))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(
                r.status(),
                StatusCode::FORBIDDEN,
                "FLAG_SECURE must block {method} {uri}"
            );
        }
        // Restore clean VD 84 window, test act_paused=true -> 403
        state
            .test_window_states
            .lock()
            .as_mut()
            .unwrap()
            .insert(84, clean_vd_win(84, "com.android.settings", false));
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/stream")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/input")
                        .body(Full::new(Bytes::from(r#"{"action":"key","keycode":4}"#)))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: false,
            allow_lockscreen_vd: true,
            vd_bubble_enabled: true,
        });

        // 6. Live PMV1 streaming (over in-memory duplex transport):
        //    verifies 32B CSPRNG token handshake, PMV1 header + packet forwarding,
        //    single-stream replacement (Viewer 2 cancels Viewer 1 WITHOUT stopping Viewer 2),
        //    FLAG_PAUSED_SENSITIVE (0x08) emission on bank app transition, AND leak-free vd_stream_stop!
        let spawn_mock_encoder =
            |mut enc: tokio::io::DuplexStream, token_tx: tokio::sync::oneshot::Sender<[u8; 32]>| {
                tokio::spawn(async move {
                    let mut tok = [0u8; 32];
                    enc.read_exact(&mut tok).await.unwrap();
                    let _ = token_tx.send(tok);

                    let mut hdr = [0u8; 16];
                    hdr[0..4].copy_from_slice(b"PMV1");
                    hdr[4] = 1; // h264
                    hdr[5] = 1; // full color range
                    hdr[8..12].copy_from_slice(&1080u32.to_be_bytes());
                    hdr[12..16].copy_from_slice(&2340u32.to_be_bytes());
                    enc.write_all(&hdr).await.unwrap();

                    let payload = b"\x00\x00\x00\x01\x67\x42";
                    let mut pkt = Vec::with_capacity(20 + payload.len());
                    pkt.extend_from_slice(&1000u64.to_be_bytes());
                    pkt.extend_from_slice(&1u32.to_be_bytes()); // FLAG_CONFIG
                    pkt.extend_from_slice(&1080u32.to_be_bytes());
                    pkt.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                    pkt.extend_from_slice(payload);
                    enc.write_all(&pkt).await.unwrap();
                    enc.flush().await.unwrap();

                    let mut drain = [0u8; 16];
                    let _ = enc.read(&mut drain).await;
                })
            };

        let (d1, e1) = tokio::io::duplex(64 * 1024);
        let (d2, e2) = tokio::io::duplex(64 * 1024);
        let (d3, e3) = tokio::io::duplex(64 * 1024);
        let (tok1_tx, tok1_rx) = tokio::sync::oneshot::channel();
        let (tok2_tx, tok2_rx) = tokio::sync::oneshot::channel();
        let (tok3_tx, tok3_rx) = tokio::sync::oneshot::channel();
        let enc1 = spawn_mock_encoder(e1, tok1_tx);
        let enc2 = spawn_mock_encoder(e2, tok2_tx);
        let enc3 = spawn_mock_encoder(e3, tok3_tx);

        let stream_info = |idx: u32| crate::android::ShellVdStreamInfo {
            socket_path: format!("/data/local/tmp/pmcp_stream_1_{idx}.sock"),
            codec: "h264".into(),
            width: 1080,
            height: 2340,
        };
        let mut pipe_map: HashMap<
            u32,
            VecDeque<(tokio::io::DuplexStream, crate::android::ShellVdStreamInfo)>,
        > = HashMap::new();
        pipe_map.insert(
            84,
            VecDeque::from([(d1, stream_info(1)), (d2, stream_info(2))]),
        );
        pipe_map.insert(85, VecDeque::from([(d3, stream_info(3))]));
        *state.test_stream_pipes.lock() = Some(pipe_map);

        // 6a. Viewer 1 connects to VD 84 -> receives 16B PMV1 header + 26B CONFIG packet
        let stream1_resp = sender
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("https://cas.phone-mcp.internal/internal/vd/84/stream?codec=h264&bitrate=6000000&fps=60")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream1_resp.status(), StatusCode::OK);
        let tok1 = tok1_rx.await.unwrap();
        assert_ne!(
            tok1, [0u8; 32],
            "32-byte CSPRNG token must be written to stream"
        );
        let mut stream1_body = stream1_resp.into_body();
        let mut s1_bytes = Vec::new();
        while s1_bytes.len() < 16 + 26 {
            let f = tokio::time::timeout(Duration::from_secs(3), stream1_body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Ok(d) = f.into_data() {
                s1_bytes.extend_from_slice(&d);
            }
        }
        assert_eq!(&s1_bytes[0..4], b"PMV1");
        assert_eq!(
            u32::from_be_bytes(s1_bytes[8..12].try_into().unwrap()),
            1080
        );
        assert_eq!(&s1_bytes[36..42], b"\x00\x00\x00\x01\x67\x42");

        // 6b. Viewer 2 replaces Viewer 1 on VD 84 -> Viewer 1 closes cleanly (NO FLAG_PAUSED_SENSITIVE, NO vd_stream_stop!)
        let stream2_resp = sender
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("https://cas.phone-mcp.internal/internal/vd/84/stream?codec=h264")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream2_resp.status(), StatusCode::OK);
        let tok2 = tok2_rx.await.unwrap();
        assert_ne!(tok2, tok1);

        // Drain Viewer 1 to EOF: must NOT emit FLAG_PAUSED_SENSITIVE and must NOT stop Viewer 2!
        while let Ok(Some(Ok(f))) =
            tokio::time::timeout(Duration::from_secs(3), stream1_body.frame()).await
        {
            if let Ok(d) = f.into_data() {
                s1_bytes.extend_from_slice(&d);
            }
        }
        assert_eq!(
            s1_bytes.len(),
            16 + 26,
            "replaced viewer must close cleanly without FLAG_PAUSED_SENSITIVE"
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            state
                .test_stream_stop_log
                .lock()
                .as_ref()
                .unwrap()
                .is_empty(),
            "replaced stream must NOT invoke vd_stream_stop on replacement stream"
        );

        let mut stream2_body = stream2_resp.into_body();
        let mut s2_bytes = Vec::new();
        while s2_bytes.len() < 16 + 26 {
            let f = tokio::time::timeout(Duration::from_secs(3), stream2_body.frame())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            if let Ok(d) = f.into_data() {
                s2_bytes.extend_from_slice(&d);
            }
        }

        // 6c. Navigate VD 84 into Layer 1 bank app -> emits 20B FLAG_PAUSED_SENSITIVE (0x08), closes stream, & stops encoder!
        state
            .handle_shell_event(crate::android::ShellHelperEvent::VdAppReady {
                display_id: 84,
                package: "com.chinamworld.bocmbci".into(),
            })
            .await;
        while let Ok(Some(Ok(f))) =
            tokio::time::timeout(Duration::from_secs(3), stream2_body.frame()).await
        {
            if let Ok(d) = f.into_data() {
                s2_bytes.extend_from_slice(&d);
            }
        }
        assert_eq!(s2_bytes.len(), 16 + 26 + 20);
        let tail = &s2_bytes[42..62];
        assert_eq!(
            u32::from_be_bytes(tail[8..12].try_into().unwrap()),
            vd_internal::PMV1_FLAG_PAUSED_SENSITIVE
        );
        assert_eq!(u32::from_be_bytes(tail[16..20].try_into().unwrap()), 0);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(*state.test_stream_stop_log.lock(), Some(vec![84]));
        // After VD 84 navigated into bank app, GET /internal/vd/84/icon AND relaunch MUST return 403 Forbidden!
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("GET")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/icon")
                        .body(Full::new(Bytes::new()))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            sender
                .send_request(
                    Request::builder()
                        .method("POST")
                        .uri("https://cas.phone-mcp.internal/internal/vd/84/input")
                        .body(Full::new(Bytes::from(r#"{"action":"relaunch"}"#)))
                        .unwrap(),
                )
                .await
                .unwrap()
                .status(),
            StatusCode::FORBIDDEN
        );

        // 6d. Client disconnect on VD 85 triggers leak-free VdStreamDropGuard -> vd_stream_stop(85)!
        let stream3_resp = sender
            .send_request(
                Request::builder()
                    .method("GET")
                    .uri("https://cas.phone-mcp.internal/internal/vd/85/stream?codec=hevc")
                    .body(Full::new(Bytes::new()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(stream3_resp.status(), StatusCode::OK);
        let _ = tok3_rx.await.unwrap();
        let mut stream3_body = stream3_resp.into_body();
        let _ = tokio::time::timeout(Duration::from_secs(3), stream3_body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        drop(stream3_body); // abrupt client disconnect!
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(*state.test_stream_stop_log.lock(), Some(vec![84, 85]));
        let _ = enc1.await;
        let _ = enc2.await;
        let _ = enc3.await;

        // 7. POST /internal/vd/85/input {"action":"destroy"} destroys VD 85 with remove_task=true & DismissedByUser
        let dst_resp = sender
            .send_request(
                Request::builder()
                    .method("POST")
                    .uri("https://cas.phone-mcp.internal/internal/vd/85/input")
                    .body(Full::new(Bytes::from(r#"{"action":"destroy"}"#)))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(dst_resp.status(), StatusCode::OK);
        assert!(!state.is_active_vd(85));
        assert_eq!(
            state.recent_vd_tombstone(85).unwrap().reason,
            VdCloseReason::DismissedByUser
        );
        assert_eq!(*state.test_destroy_log.lock(), Some(vec![(Some(85), true)]));

        drop(ev_body);
        drop(sender);
        drv_h.abort();
        srv.abort();
        cancel.cancel();
        state.store.shutdown();
    }
}
