//! QR rendezvous for a new pair of machines. The only pre-TLS records are
//! MAC-authenticated temporary public trust anchors. Never accept application
//! data, a request, or a grant until the pinned mutual TLS handshake finishes.
use crate::{
    enrollment::validate_name,
    pqc::{build_client_tls_config, generate_root_ca, issue_client_cert},
    pqc::{hex_decode, hex_encode, parse_sha384_hex, random_bytes, sha384},
    types::ClientRole,
};
use anyhow::{Context, Result, ensure};
use aws_lc_rs::hmac;
use serde::{Deserialize, Serialize};
use std::net::SocketAddrV4;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

pub const PAIR_HOST: &str = "pair.phone-mcp.internal";
const MAX_RECORD: usize = 65536;

pub struct Invitation {
    pub addr: SocketAddrV4,
    pub name: String,
    pub digest: String,
    pub expiry: i64,
    key: Zeroizing<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Anchor {
    pub ca: String,
    pub pin: String,
    pub nonce: String,
}

impl Anchor {
    pub fn new(ca: String, pin: String) -> Result<Self> {
        Ok(Self {
            ca,
            pin,
            nonce: hex_encode(random_bytes::<32>()?.as_ref()),
        })
    }
}

pub fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

impl Invitation {
    pub fn create(addr: SocketAddrV4, name: String, digest: String) -> Result<Self> {
        let ticket = Self {
            addr,
            name,
            digest,
            expiry: now() + 180,
            key: Zeroizing::new(random_bytes::<32>()?.to_vec()),
        };
        ticket.validate()?;
        Ok(ticket)
    }
    pub fn encode(&self) -> Zeroizing<String> {
        Zeroizing::new(format!(
            "prism-mcp://pair/{}/{}/{}/{}/{}",
            self.addr,
            self.name,
            self.digest,
            self.expiry,
            hex_encode(&self.key)
        ))
    }
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(raw.is_ascii() && raw.len() <= 320, "invalid invitation");
        let segments: Vec<_> = raw
            .strip_prefix("prism-mcp://pair/")
            .context("invalid invitation")?
            .split('/')
            .collect();
        let [addr, name, digest, expiry, key] = segments.as_slice() else {
            anyhow::bail!("invalid invitation")
        };
        let ticket = Self {
            addr: addr.parse()?,
            name: name.to_string(),
            digest: digest.to_string(),
            expiry: expiry.parse()?,
            key: Zeroizing::new(hex_decode(key)?),
        };
        ticket.validate()?;
        Ok(ticket)
    }
    pub fn validate(&self) -> Result<()> {
        validate_name(&self.name)?;
        parse_sha384_hex(&self.digest)?;
        ensure!(
            self.key.len() == 32 && (1..=180).contains(&self.expiry.saturating_sub(now())),
            "invalid or expired QR"
        );
        ensure!(
            self.addr.port() >= 1024
                && (self.addr.ip().is_private() || self.addr.ip().is_loopback()),
            "private IPv4 required"
        );
        Ok(())
    }
    fn mac_input(&self, challenge: Option<&[u8; 48]>, body: &[u8]) -> Vec<u8> {
        let mut data = format!(
            "prism-mcp-pair-v1/{}/{}/{}/{}/",
            self.addr, self.name, self.digest, self.expiry
        )
        .into_bytes();
        if let Some(c) = challenge {
            data.extend_from_slice(b"phone/");
            data.extend_from_slice(c);
        } else {
            data.extend_from_slice(b"desktop/");
        }
        data.extend_from_slice(body);
        data
    }
    /// Prepare the phone's ephemeral TLS identity and pin the desktop's one.
    pub async fn phone_config(
        &self,
        socket: &mut (impl AsyncRead + AsyncWrite + Unpin),
    ) -> Result<std::sync::Arc<rustls::ClientConfig>> {
        let (remote, challenge) = self.receive(socket, None).await?;
        let ca = generate_root_ca("Prism one-time phone", 1)?;
        let (cert, key, pin) = issue_client_cert(
            "phone",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            1,
        )?;
        let ours = Anchor::new(ca.ca_cert_pem, pin)?;
        self.send(socket, &ours, Some(&challenge)).await?;
        build_client_tls_config(
            remote.ca.as_bytes(),
            cert.as_bytes(),
            key.as_bytes(),
            parse_sha384_hex(&remote.pin)?,
        )
    }

    pub async fn send(
        &self,
        io: &mut (impl AsyncWrite + Unpin),
        anchor: &Anchor,
        challenge: Option<&[u8; 48]>,
    ) -> Result<[u8; 48]> {
        self.validate()?;
        let body = serde_json::to_vec(anchor)?;
        let tag = hmac::sign(
            &hmac::Key::new(hmac::HMAC_SHA384, &self.key),
            &self.mac_input(challenge, &body),
        );
        io.write_all(tag.as_ref()).await?;
        write_record(io, &body).await?;
        Ok(sha384(&body))
    }
    pub async fn receive(
        &self,
        io: &mut (impl AsyncRead + Unpin),
        challenge: Option<&[u8; 48]>,
    ) -> Result<(Anchor, [u8; 48])> {
        let mut tag = [0; 48];
        io.read_exact(&mut tag).await?;
        let body = read_record(io).await?;
        self.validate()?;
        hmac::verify(
            &hmac::Key::new(hmac::HMAC_SHA384, &self.key),
            &self.mac_input(challenge, &body),
            &tag,
        )
        .map_err(|_| anyhow::anyhow!("untrusted pairing peer"))?;
        let anchor: Anchor = serde_json::from_slice(&body)?;
        parse_sha384_hex(&anchor.pin)?;
        Ok((anchor, sha384(&body)))
    }
}
pub async fn write_record(io: &mut (impl AsyncWrite + Unpin), data: &[u8]) -> Result<()> {
    ensure!(
        (1..=MAX_RECORD).contains(&data.len()),
        "invalid record length"
    );
    io.write_u32(data.len() as u32).await?;
    io.write_all(data).await?;
    io.flush().await?;
    Ok(())
}
pub async fn read_record(io: &mut (impl AsyncRead + Unpin)) -> Result<Vec<u8>> {
    let n = io.read_u32().await? as usize;
    ensure!((1..=MAX_RECORD).contains(&n), "invalid record length");
    let mut b = vec![0; n];
    io.read_exact(&mut b).await?;
    Ok(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn ticket_is_time_address_role_and_challenge_bound() {
        let mut q = Invitation::create(
            "127.0.0.1:5301".parse().unwrap(),
            "desktop".into(),
            "ab".repeat(48),
        )
        .unwrap();
        let link = q.encode();
        assert!(Invitation::parse(&link.replace("127.0.0.1", "8.8.8.8")).is_err());
        let peer = Invitation::parse(&link).unwrap();
        let a = Anchor::new("public".into(), "ab".repeat(48)).unwrap();
        let mut buf = vec![];
        q.send(&mut buf, &a, Some(&[3; 48])).await.unwrap();
        assert!(peer.receive(&mut &buf[..], Some(&[3; 48])).await.is_ok());
        assert!(peer.receive(&mut &buf[..], Some(&[4; 48])).await.is_err());
        assert!(peer.receive(&mut &buf[..], None).await.is_err());
        buf[2] ^= 1;
        assert!(peer.receive(&mut &buf[..], Some(&[3; 48])).await.is_err());
        q.expiry = now() - 1;
        assert!(Invitation::parse(&q.encode()).is_err());
    }
}
