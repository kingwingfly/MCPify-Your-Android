mod act_auth;
mod actuation;
mod android;
mod bridge_ipc;
mod gate;
mod image_som;
mod mcp_act;
mod mcp_readonly;
mod screen_tree;
mod state;
mod storage;
mod sys_unix;

use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use axum::Router;
use axum::body::Body;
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
use phone_mcp_core::types::{RuntimeMode, TlsSessionAuth};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tower::Service;
use zeroize::Zeroizing;

use crate::act_auth::ActAuthGuard;
use crate::mcp_act::ActMcpServer;
use crate::mcp_readonly::ReadonlyMcpServer;
use crate::state::{DaemonState, VD_IDLE_TIMEOUT_SECS, now_epoch_ms};

#[derive(Debug, Parser)]
#[command(name = "phone-mcpd", about = "Standalone PQC-secured Android Phone MCP Daemon")]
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
    /// Generate on-device ML-DSA-87 server private key (0600) and print signed ServerCsr JSON to stdout.
    InitCsr {
        /// Server Common Name / primary SAN.
        #[arg(long, default_value = "cas.phone-mcp.internal")]
        cn: String,
        /// Additional SANs (defaults include cn, localhost, 127.0.0.1).
        #[arg(long = "san")]
        sans: Vec<String>,
    },
    /// Import 64-hex (32-byte) noroot IPC secret from stdin into <data_dir>/noroot_ipc.secret (0600).
    ImportNorootKey,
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
        Commands::InitCsr { cn, sans } => cmd_init_csr(&paths, &cn, sans),
        Commands::ImportNorootKey => cmd_import_noroot_key(&paths),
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

fn cmd_import_noroot_key(paths: &ModePaths) -> Result<()> {
    sys_unix::disable_core_dumps()?;
    paths.ensure_dirs()?;

    let mut input = Zeroizing::new(String::new());
    std::io::stdin()
        .read_to_string(&mut input)
        .context("read noroot IPC key from stdin")?;
    let trimmed = input.trim();
    let decoded = Zeroizing::new(hex_decode(trimmed).context("noroot key must be valid hex")?);
    if decoded.len() != 32 {
        bail!(
            "noroot IPC key must decode to exactly 32 bytes (64 hex chars), got {} bytes",
            decoded.len()
        );
    }
    let normalized = Zeroizing::new(hex_encode(&decoded));
    write_secret_file(&paths.noroot_secret_path, normalized.as_bytes())?;
    println!(
        "Imported 32-byte noroot IPC secret to {} (0600)",
        paths.noroot_secret_path.display()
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
    let as_str = std::str::from_utf8(&raw).context("master.key is neither 32 raw bytes nor UTF-8 hex")?;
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
    allowed_hosts: Vec<String>,
    cancel: &CancellationToken,
) -> Router {
    let ro_cfg = StreamableHttpServerConfig::default()
        .with_allowed_hosts(allowed_hosts.clone())
        .with_cancellation_token(cancel.child_token());
    let ro_state = state.clone();
    let readonly_svc = StreamableHttpService::new(
        move || Ok(ReadonlyMcpServer::new(ro_state.clone())),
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

async fn dispatch_authed_http(
    req: Request<Incoming>,
    mut router: Router,
    auth: TlsSessionAuth,
    act_guard: ActAuthGuard,
) -> Result<axum::response::Response, std::convert::Infallible> {
    let path = req.uri().path();
    if path == "/mcp/readonly" || path.starts_with("/mcp/readonly/") {
        if !auth.role.allows_readonly() {
            return Ok(axum::response::Response::builder()
                .status(StatusCode::FORBIDDEN)
                .body(Body::empty())
                .unwrap());
        }
        let mut req = req.map(Body::new);
        req.extensions_mut().insert(auth);
        return router.call(req).await;
    }

    if path == "/mcp/act" || path.starts_with("/mcp/act/") {
        return match act_guard.authenticate_request(req, &auth).await {
            Ok(authed_req) => router.call(authed_req).await,
            Err(err_resp) => Ok(err_resp),
        };
    }

    // Strictly 404 all other paths (no unauthenticated or authenticated /healthz over TCP)
    Ok(axum::response::Response::builder()
        .status(StatusCode::NOT_FOUND)
        .body(Body::empty())
        .unwrap())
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
    let srv_key_pem = Zeroizing::new(
        std::fs::read(&paths.server_key_path)
            .with_context(|| format!("read server key {}", paths.server_key_path.display()))?,
    );
    let tls_cfg = build_server_tls_config(&ca_pem, &srv_cert_pem, &srv_key_pem)?;
    let acceptor = TlsAcceptor::from(tls_cfg);

    // Ensure allowed_clients.toml exists and parses cleanly at startup
    let _ = AllowedClients::load(&paths.allowed_clients_path)
        .with_context(|| format!("load allowlist {}", paths.allowed_clients_path.display()))?;

    let state = DaemonState::new(mode, paths.clone(), config.clone(), master_key, rules_file.rules)?;
    state.write_health_file().await?;

    let cancel = CancellationToken::new();

    // 1. Background Bridge IPC supervisor
    bridge_ipc::spawn_bridge_supervisor(state.clone(), cancel.clone());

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
                        if let Some(vd) = bg_state.active_vd_state() {
                            let idle_ms = now_epoch_ms().saturating_sub(vd.last_used_ms);
                            if idle_ms >= (VD_IDLE_TIMEOUT_SECS as i64) * 1_000 {
                                tracing::info!(
                                    display_id = vd.display_id,
                                    idle_secs = idle_ms / 1_000,
                                    "VirtualDisplay idle timeout reached; destroying"
                                );
                                let _ = bg_state.destroy_vd().await;
                            }
                        }
                        let _ = bg_state.write_health_file().await;
                    }
                    _ = ttl_tick.tick() => {
                        let retention_ms = i64::from(bg_state.config.retention_days.max(1)) * 86_400_000;
                        let cutoff = now_epoch_ms().saturating_sub(retention_ms);
                        match bg_state.store.purge_older_than(cutoff, bg_state.config.max_events).await {
                            Ok(n) if n > 0 => tracing::info!(purged = n, "TTL event reaper purged expired rows"),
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
    let app = build_dual_mcp_router(state.clone(), allowed_hosts, &cancel);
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

    let allowlist_path = Arc::new(paths.allowed_clients_path.clone());

    loop {
        tokio::select! {
            _ = shutdown_signal() => {
                tracing::info!("shutdown signal received");
                break;
            }
            accept_res = listener.accept() => {
                let (tcp, peer_addr) = match accept_res {
                    Ok(v) => v,
                    Err(e) => {
                        tracing::warn!(error = %e, "TCP accept error");
                        continue;
                    }
                };
                let _ = tcp.set_nodelay(true);
                let acceptor = acceptor.clone();
                let app = app.clone();
                let act_guard = act_guard.clone();
                let allowlist_path = allowlist_path.clone();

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

                    let svc = tower::service_fn(move |req: Request<Incoming>| {
                        dispatch_authed_http(req, app.clone(), session_auth.clone(), act_guard.clone())
                    });

                    let io = TokioIo::new(tls_stream);
                    let hyper_svc = TowerToHyperService::new(svc);
                    if let Err(e) = AutoServerBuilder::new(TokioExecutor::new())
                        .serve_connection(io, hyper_svc)
                        .await
                    {
                        tracing::debug!(%peer_addr, error = %e, "HTTP connection closed");
                    }
                });
            }
        }
    }

    cancel.cancel();
    let _ = state.destroy_vd().await;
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
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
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
        ACT_MAX_BODY_BYTES, HEADER_ACT_NONCE, HEADER_ACT_SIG, HEADER_ACT_TS,
        build_act_transcript, build_client_tls_config, export_client_keying_material,
        generate_act_nonce, generate_root_ca, issue_client_cert, parse_sha384_hex, sha384,
        sign_act_request, verify_and_sign_server_csr,
    };
    use phone_mcp_core::types::{ClientRole, EventSource, KillSwitch};
    use rustls::pki_types::ServerName;
    use tempfile::tempdir;
    use tokio_rustls::TlsConnector;

    use crate::storage::NewEvent;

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
            Some(parse_sha384_hex(&srv_fp_hex).unwrap()),
        )
        .unwrap();

        let mcp_cfg = StreamableHttpServerConfig::default().with_allowed_hosts([
            "cas.phone-mcp.internal",
            "localhost",
            "127.0.0.1",
        ]);
        let factory_state = state.clone();
        let ro_svc = StreamableHttpService::new(
            move || Ok(ReadonlyMcpServer::new(factory_state.clone())),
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
            .connect(ServerName::try_from("cas.phone-mcp.internal").unwrap(), cli_io)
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

        // tools/list -> must expose ONLY our 5 readonly tools (zero mutating/act tools!)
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
            list_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
        .unwrap();
        for expected in [
            "list_conversations",
            "query_notifications",
            "list_capture_rules",
            "get_screen_tree",
            "get_screen_image",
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
            call_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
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
            res_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
        .unwrap();
        assert!(res_body.contains("phone://rules"));

        drop(sender);
        driver_task.abort();
        srv_task.abort();
        let srv_exporter = exp_rx.await.unwrap();
        assert_eq!(srv_exporter.as_ref(), cli_exporter.as_ref());
        state.store.shutdown();
    }

    fn sign_http_req(
        method: &str,
        uri: &str,
        sid: &str,
        ts: i64,
        nonce: &str,
        exporter: &[u8; 32],
        body: &[u8],
        key_pem: &str,
    ) -> Request<Full<Bytes>> {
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
        let (act_cert_pem, act_key_pem, act_fp_hex) = issue_client_cert(
            "mac-act",
            ClientRole::Act,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();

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
            })
            .await
            .unwrap();

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let srv_pin = Some(parse_sha384_hex(&srv_fp_hex).unwrap());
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
            vec![
                "cas.phone-mcp.internal".into(),
                "localhost".into(),
                "127.0.0.1".into(),
            ],
            &cancel,
        );
        let act_guard = ActAuthGuard::new(600.0, 20.0);
        let acceptor = TlsAcceptor::from(srv_cfg);

        // --- A. client-readonly MUST get 403 Forbidden on /mcp/act ---
        {
            let (srv_io, cli_io) = tokio::io::duplex(256 * 1024);
            let acc = acceptor.clone();
            let al = allowlist.clone();
            let router = app.clone();
            let guard = act_guard.clone();
            let srv = tokio::spawn(async move {
                let tls = acc.accept(srv_io).await.unwrap();
                let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
                let svc = tower::service_fn(move |req: Request<Incoming>| {
                    dispatch_authed_http(req, router.clone(), auth.clone(), guard.clone())
                });
                let _ = AutoServerBuilder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                    .await;
            });

            let cli_tls = TlsConnector::from(ro_cli_cfg)
                .connect(ServerName::try_from("cas.phone-mcp.internal").unwrap(), cli_io)
                .await
                .unwrap();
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
            drv_h.abort();
            srv.abort();
        }

        // --- B. client-act full channel-bound verification + tamper/replay/size/elicitation checks ---
        let (srv_io, cli_io) = tokio::io::duplex(512 * 1024);
        let acc = acceptor.clone();
        let al = allowlist.clone();
        let router = app.clone();
        let guard = act_guard.clone();
        let srv = tokio::spawn(async move {
            let tls = acc.accept(srv_io).await.unwrap();
            let auth = extract_server_session_auth(tls.get_ref().1, &al).unwrap();
            let svc = tower::service_fn(move |req: Request<Incoming>| {
                dispatch_authed_http(req, router.clone(), auth.clone(), guard.clone())
            });
            let _ = AutoServerBuilder::new(TokioExecutor::new())
                .serve_connection(TokioIo::new(tls), TowerToHyperService::new(svc))
                .await;
        });

        let cli_tls = TlsConnector::from(act_cli_cfg)
            .connect(ServerName::try_from("cas.phone-mcp.internal").unwrap(), cli_io)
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
        let init_req = sign_http_req(
            "POST",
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
        let replay_req = sign_http_req(
            "POST",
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
        let expired_req = sign_http_req(
            "POST",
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
        let bad_exp_req = sign_http_req(
            "POST",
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
        let mut tampered_req = sign_http_req(
            "POST",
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
        let big_req = sign_http_req(
            "POST",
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
        let notif_req = sign_http_req(
            "POST",
            act_uri,
            &sid,
            now_ts(),
            &generate_act_nonce().unwrap(),
            &cli_exporter,
            notif_body,
            &act_key_pem,
        );
        assert!(sender.send_request(notif_req).await.unwrap().status().is_success());

        let list_body = br#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let list_req = sign_http_req(
            "POST",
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
            list_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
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
        ] {
            assert!(list_text.contains(tool_name), "missing /mcp/act tool {tool_name}");
        }
        assert!(list_text.contains("display_id"), "missing display_id in /mcp/act tool schemas");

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
            .send_request(sign_http_req(
                "POST",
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
        assert!(vd_status_txt.contains("idle_timeout_secs"), "got: {vd_status_txt}");
        assert!(vd_status_txt.contains("600"), "got: {vd_status_txt}");
        assert!(vd_status_txt.contains("allow_lockscreen_vd"), "got: {vd_status_txt}");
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
            .send_request(sign_http_req(
                "POST",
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
            .send_request(sign_http_req(
                "POST",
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
        assert!(bad_vd_tap_txt.contains("INVALID_DISPLAY_ID"), "got: {bad_vd_tap_txt}");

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
        let del_req = sign_http_req(
            "POST",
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
            del_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
        .unwrap();
        assert!(del_text.contains("ELICITATION_UNSUPPORTED"), "got: {del_text}");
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
        let mr_req = sign_http_req(
            "POST",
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
            mr_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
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
            .send_request(sign_http_req(
                "POST",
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
            .send_request(sign_http_req(
                "POST",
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
            .send_request(sign_http_req(
                "POST",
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
        let bank_req = sign_http_req(
            "POST",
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
            bank_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
        .unwrap();
        assert!(bank_text.contains("BLOCKED_SENSITIVE_CONTEXT"), "got: {bank_text}");

        // 10. Kill-switch act_paused blocks launch_app even for benign package
        state.set_kill_switch(KillSwitch {
            capture_paused: false,
            act_paused: true,
            allow_lockscreen_vd: false,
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
        let paused_req = sign_http_req(
            "POST",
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
            paused_resp.into_body().collect().await.unwrap().to_bytes().to_vec(),
        )
        .unwrap();
        assert!(paused_text.contains("ACT_PAUSED_BY_USER"), "got: {paused_text}");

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
            .send_request(sign_http_req(
                "POST",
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
        assert!(paused_vd_txt.contains("ACT_PAUSED_BY_USER"), "got: {paused_vd_txt}");

        drop(sender);
        drv_h.abort();
        srv.abort();
        cancel.cancel();
        state.store.shutdown();
    }
}
