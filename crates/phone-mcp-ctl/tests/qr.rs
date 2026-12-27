//! Private loopback only. Decode the actual SVG, exercise both endpoints of
//! enrollment, and sign a simulated phone grant without using a device.
use anyhow::{Result, ensure};
use phone_mcp_core::{
    config::{DEFAULT_SERVER_NAME, ProxyConfig},
    enrollment::{AgentGrant, AgentRequest},
    invitation::{Invitation, PAIR_HOST, read_record, write_record},
    pqc::{
        approve_client_csr, create_private_dir_all, generate_root_ca, hex_encode, random_bytes,
        sha384_hex,
    },
    types::ClientRole,
};
use std::{
    fs,
    path::PathBuf,
    process::{Command, Stdio},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::TcpStream,
    time::{sleep, timeout},
};
use tokio_rustls::TlsConnector;

struct Profile(PathBuf);
impl Drop for Profile {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
#[ignore = "requires rsvg-convert and zbarimg"]
async fn enroll_using_qr_over_loopback() -> Result<()> {
    run_pair(false).await?;
    run_pair(true).await
}

async fn run_pair(panel: bool) -> Result<()> {
    let dir = std::env::temp_dir().join(format!(
        "prism-qr-{}",
        hex_encode(random_bytes::<16>()?.as_ref())
    ));
    create_private_dir_all(&dir)?;
    let dir = Profile(dir);
    let pki = dir.0.join("pki");
    let svg = dir.0.join("ticket.svg");
    let png = dir.0.join("ticket.png");
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_phone-mcp-ctl"))
        .arg("--pki-dir")
        .arg(&pki)
        .args([
            "agent",
            "pair",
            "--name",
            "office",
            "--listen",
            "127.0.0.1:0",
            "--svg",
        ])
        .arg(&svg)
        .args(panel.then_some("--panel"))
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    timeout(Duration::from_secs(20), async {
        let mut progress = BufReader::new(child.stdout.take().unwrap()).lines();
        while !fs::read(&svg).is_ok_and(|v| v.ends_with(b"</svg>")) {
            ensure!(
                child.try_wait()?.is_none(),
                "pair exited before generating QR"
            );
            sleep(Duration::from_millis(30)).await;
        }
        ensure!(
            Command::new("rsvg-convert")
                .arg("-o")
                .arg(&png)
                .arg(&svg)
                .status()?
                .success()
        );
        let decoded = Command::new("zbarimg")
            .args(["-q", "--raw"])
            .arg(&png)
            .output()?;
        ensure!(decoded.status.success(), "QR not decodable");
        let ticket = Invitation::parse(std::str::from_utf8(&decoded.stdout)?.trim())?;
        if panel {
            ensure!(
                progress.next_line().await?
                    == Some(format!("READY {} {}", ticket.digest, ticket.addr)),
                "missing panel invitation status"
            );
        }
        ensure!(ticket.addr.ip().is_loopback() && ticket.name == "office");
        let mut socket = TcpStream::connect(ticket.addr).await?;
        let config = ticket.phone_config(&mut socket).await?;
        let mut tls = TlsConnector::from(config)
            .connect(PAIR_HOST.try_into()?, socket)
            .await?;
        let bytes = read_record(&mut tls).await?;
        ensure!(sha384_hex(&bytes) == ticket.digest);
        let req: AgentRequest = serde_json::from_slice(&bytes)?;
        ensure!(req.name == ticket.name);
        let ca = generate_root_ca("test phone", 2)?;
        let issue =
            |csr, role| approve_client_csr(csr, &req.name, role, &ca.ca_key_pem, &ca.ca_meta, 1);
        let grant = AgentGrant {
            request_sha384: ticket.digest,
            server_name: DEFAULT_SERVER_NAME.into(),
            server_cert_sha384: "ab".repeat(48),
            port: 8765,
            readonly_cert_pem: issue(&req.readonly, ClientRole::Readonly)?.0,
            act_cert_pem: issue(&req.act, ClientRole::Act)?.0,
            ca_cert_pem: ca.ca_cert_pem,
            name: req.name,
        };
        write_record(&mut tls, &serde_json::to_vec(&grant)?).await?;
        if panel {
            ensure!(
                progress.next_line().await?.as_deref() == Some("CONFIRM"),
                "missing panel pin prompt"
            );
        }
        let mut stdin = child.stdin.take().unwrap();
        stdin
            .write_all(format!("{}\n", &grant.server_cert_sha384[..16]).as_bytes())
            .await?;
        ensure!(child.wait().await?.success());
        let cfg = ProxyConfig::load(&dir.0.join("proxy.toml"))?;
        ensure!(
            cfg.server_cert_sha384 == grant.server_cert_sha384
                && cfg.target_addr == "127.0.0.1:8765"
        );
        ensure!(fs::read_to_string(cfg.ca_cert_path)? == grant.ca_cert_pem);
        ensure!(!pki.join("ca.key").exists() && !pki.join("authority.key").exists());
        Ok::<_, anyhow::Error>(())
    })
    .await?
}
