//! Only called by an unlocked, authenticated root Manager, after local review.
//! The phone dials out. Never add a public enrollment route to the MCP listener.
use crate::{authority, state::DaemonState};
use anyhow::{Context, Result, ensure};
use phone_mcp_core::{
    config::AgentApproval,
    enrollment::AgentGrant,
    invitation::{Invitation, PAIR_HOST, read_record, write_record},
    pqc::{sha384_hex, write_secret_file},
};
use std::{net::SocketAddrV4, time::Duration};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

pub async fn enable_lan(state: &DaemonState, addr: SocketAddrV4) -> Result<()> {
    let base: SocketAddrV4 = state.config.listen_addr.parse()?;
    ensure!(
        base.ip().is_loopback()
            && addr.ip().is_private()
            && addr.port() == base.port()
            && addr.port() >= 1024,
        "invalid address"
    );
    if let Some(active) = state.lan.borrow().as_ref() {
        ensure!(
            active.local_addr()? == addr.into(),
            "stop existing LAN access first"
        );
        return Ok(());
    }
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .context("LAN_BIND_FAILED")?;
    write_secret_file(
        &state.paths.data_dir.join("last-lan.txt"),
        addr.to_string().as_bytes(),
    )?;
    state.lan.send_replace(Some(std::sync::Arc::new(listener)));
    Ok(())
}

pub async fn start(state: &DaemonState, payload: serde_json::Value) -> Result<()> {
    let approval: AgentApproval = serde_json::from_value(
        payload
            .get("approval")
            .cloned()
            .unwrap_or_else(|| "desktop".into()),
    )?;
    let invite = Invitation::parse(payload["invite"].as_str().context("missing QR")?)?;
    ensure!(
        state.paths.pki_dir.join("authority.json").is_file(),
        "phone managed CA required"
    );
    let already_enabled = state.lan.borrow().is_some();
    let outcome =
        tokio::time::timeout(Duration::from_secs(8), exchange(state, invite, approval)).await;
    if !matches!(outcome, Ok(Ok(()))) && !already_enabled {
        state.lan.send_replace(None);
    }
    outcome?
}

async fn exchange(state: &DaemonState, invite: Invitation, approval: AgentApproval) -> Result<()> {
    let mut socket = TcpStream::connect(invite.addr).await?;
    socket.set_nodelay(true)?;
    let local = socket.local_addr()?;
    let config = invite.phone_config(&mut socket).await?;
    let mut tls = TlsConnector::from(config)
        .connect(PAIR_HOST.try_into()?, socket)
        .await?;
    let csr = read_record(&mut tls).await?;
    ensure!(
        sha384_hex(&csr) == invite.digest,
        "request does not match QR"
    );
    if !local.ip().is_loopback() {
        let base: SocketAddrV4 = state.config.listen_addr.parse()?;
        let std::net::IpAddr::V4(ip) = local.ip() else {
            anyhow::bail!("IPv4 required")
        };
        enable_lan(state, SocketAddrV4::new(ip, base.port())).await?;
    }
    invite.validate()?;
    ensure!(!crate::gate::probe_keyguard_locked().await, "PHONE_LOCKED");
    let grant = authority::local_command(
        &state.paths,
        state.mode,
        &[
            "approve",
            "--approval",
            authority::approval_arg(approval),
            "--name",
            &invite.name,
            "--sha384",
            &invite.digest,
        ],
        &csr,
    )
    .await?;
    let parsed: AgentGrant = serde_json::from_slice(&grant)?;
    ensure!(
        parsed.name == invite.name && parsed.request_sha384 == invite.digest,
        "grant mismatch"
    );
    write_record(&mut tls, &grant).await?;
    Ok(())
}
