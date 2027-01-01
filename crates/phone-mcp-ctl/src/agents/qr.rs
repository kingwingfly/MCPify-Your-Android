//! The listener lives for one enrollment only. No HTTP or proxy routes.
use super::*;
use phone_mcp_core::{
    invitation::{Anchor, Invitation, PAIR_HOST, read_record, write_record},
    pqc::{
        build_server_tls_config, generate_root_ca, generate_server_key_and_csr,
        verify_and_sign_server_csr,
    },
};
use std::{net::SocketAddrV4, time::Duration};
use tokio::net::TcpListener;

pub(super) async fn listen(
    addr: SocketAddrV4,
    name: &str,
    raw: &[u8],
    svg: Option<&Path>,
    panel: bool,
) -> Result<(Vec<u8>, std::net::IpAddr)> {
    let listener = TcpListener::bind(addr).await?;
    let std::net::SocketAddr::V4(endpoint) = listener.local_addr()? else {
        anyhow::bail!("IPv4 required")
    };
    let ticket = Invitation::create(endpoint, name.into(), sha384_hex(raw))?;
    let qr = qrcodegen::QrCode::encode_text(&ticket.encode(), qrcodegen::QrCodeEcc::Medium)
        .map_err(|_| anyhow::anyhow!("invitation too long"))?;
    if !panel {
        eprintln!(
            "Scan in a trusted scanner and open Prism Manager. Confirm the name and fingerprint within 3 minutes.\n{name}  {}\n{}",
            endpoint, ticket.digest
        );
    }
    if let Some(path) = svg {
        let size = qr.size() + 8;
        let mut doc = format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="640" height="640" viewBox="-4 -4 {size} {size}" shape-rendering="crispEdges"><rect x="-4" y="-4" width="{size}" height="{size}" fill="white"/><path d=""#
        );
        for y in 0..qr.size() {
            for x in 0..qr.size() {
                if qr.get_module(x, y) {
                    doc.push_str(&format!("M{x} {y}h1v1h-1z"))
                }
            }
        }
        doc.push_str("\"/></svg>");
        let mut file = fs::OpenOptions::new();
        file.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            file.mode(0o600);
        }
        file.open(path)?.write_all(doc.as_bytes())?;
        if panel {
            println!("READY {} {endpoint}", ticket.digest);
            std::io::stdout().flush()?;
        } else {
            eprintln!(
                "Private, short-lived QR written to {}. Remove it after scanning.",
                path.display()
            );
        }
    } else {
        for y in (-4..qr.size() + 4).step_by(2) {
            let line: String = (-4..qr.size() + 4)
                .map(|x| match (qr.get_module(x, y), qr.get_module(x, y + 1)) {
                    (true, true) => '█',
                    (true, false) => '▀',
                    (false, true) => '▄',
                    _ => ' ',
                })
                .collect();
            eprintln!("\x1b[30;47m{line}\x1b[0m");
        }
    }
    let ca = generate_root_ca("Prism one-time desktop", 1)?;
    let (key, csr) = generate_server_key_and_csr(PAIR_HOST, &[PAIR_HOST.into()])?;
    let (cert, pin) = verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 1)?;
    loop {
        ticket.validate()?;
        let (mut io, peer) = listener.accept().await?;
        if !matches!(peer.ip(),std::net::IpAddr::V4(ip) if ip.is_private()||ip.is_loopback()) {
            continue;
        }
        let connect = async {
            let hello = Anchor::new(ca.ca_cert_pem.clone(), pin.clone())?;
            let challenge = ticket.send(&mut io, &hello, None).await?;
            let (remote, _) = ticket.receive(&mut io, Some(&challenge)).await?;
            let config =
                build_server_tls_config(remote.ca.as_bytes(), cert.as_bytes(), key.as_bytes())?;
            let tls = tokio_rustls::TlsAcceptor::from(config).accept(io).await?;
            let peer_leaf = tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|c| c.first())
                .context("missing client")?;
            ensure!(
                sha384(peer_leaf.as_ref()) == parse_sha384_hex(&remote.pin)?,
                "unexpected pairing client"
            );
            Ok::<_, anyhow::Error>(tls)
        };
        let Ok(Ok(mut tls)) = tokio::time::timeout(Duration::from_secs(4), connect).await else {
            continue;
        };
        ticket.validate()?;
        write_record(&mut tls, raw).await?;
        let response =
            tokio::time::timeout(Duration::from_secs(12), read_record(&mut tls)).await??;
        let grant: AgentGrant = serde_json::from_slice(&response)?;
        ensure!(
            grant.request_sha384 == ticket.digest && grant.name == name,
            "wrong grant"
        );
        return Ok((response, peer.ip()));
    }
}

pub(super) fn run(
    pki: &Path,
    name: &str,
    addr: SocketAddrV4,
    svg: Option<&Path>,
    panel: bool,
) -> Result<()> {
    validate_name(name)?;
    ensure!(!panel || svg.is_some(), "panel pairing needs a private SVG");
    ensure!(
        !resolve_proxy_config_path(pki, None).exists(),
        "profile already enrolled"
    );
    let path = pki.join("request.json");
    let raw = if path.exists() {
        let raw = fs::read(path)?;
        let req: AgentRequest = serde_json::from_slice(&raw)?;
        ensure!(req.name == name, "profile belongs to another identity");
        raw
    } else {
        request(pki, name)?
    };
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let (grant, ip) = rt.block_on(async {
        tokio::time::timeout(
            Duration::from_secs(180),
            listen(addr, name, &raw, svg, panel),
        )
        .await
    })??;
    let parsed: AgentGrant = serde_json::from_slice(&grant)?;
    if panel {
        println!("CONFIRM");
        std::io::stdout().flush()?;
    } else {
        eprintln!(
            "Compare the phone server fingerprint in Prism Manager.\nType its first 16 hex digits to trust this phone:"
        );
    }
    let mut confirm = String::new();
    std::io::stdin().read_line(&mut confirm)?;
    parse_sha384_hex(&parsed.server_cert_sha384)?;
    ensure!(
        confirm
            .trim()
            .eq_ignore_ascii_case(&parsed.server_cert_sha384[..16]),
        "server fingerprint not confirmed"
    );
    install(pki, &grant, &sha384_hex(&grant), None, super::Install::New)?;
    let file = resolve_proxy_config_path(pki, None);
    let mut cfg = ProxyConfig::load(&file)?;
    cfg.target_addr = std::net::SocketAddr::new(ip, parsed.port).to_string();
    cfg.save(&file)
}
