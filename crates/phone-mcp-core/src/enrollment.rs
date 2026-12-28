//! Public artifacts exchanged between an agent and the phone's local CA.
//! The signing key and both client private keys stay at their point of origin.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use crate::pqc::ClientCsr;

pub const MAX_REQUEST_BYTES: usize = 64 * 1024;

pub fn validate_name(name: &str) -> Result<()> {
    ensure!(
        (1..=32).contains(&name.len())
            && name.as_bytes()[0].is_ascii_lowercase()
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
            && !name.ends_with('-'),
        "choose a 1-32 character identity name with lowercase letters, digits and internal hyphens"
    );
    Ok(())
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentRequest {
    pub name: String,
    pub readonly: ClientCsr,
    pub act: ClientCsr,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentGrant {
    pub name: String,
    pub request_sha384: String,
    pub ca_cert_pem: String,
    pub server_name: String,
    pub server_cert_sha384: String,
    pub port: u16,
    pub readonly_cert_pem: String,
    pub act_cert_pem: String,
}

/// Public proof that both current leaves correspond to the original request.
/// The local authority still checks the active pins and prior approval.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RenewalRequest {
    pub request: String,
    pub readonly_cert_pem: String,
    pub act_cert_pem: String,
}

pub const RENEW_BEFORE_SECS: i64 = 7 * 86_400;

pub fn certificate_expiry(pem: &[u8]) -> Result<i64> {
    let certs = crate::pqc::load_certs_pem(pem)?;
    let (_, cert) = x509_parser::parse_x509_certificate(certs[0].as_ref())?;
    Ok(cert.validity().not_after.timestamp())
}

pub fn renewal_due(end: i64) -> bool {
    end <= time::OffsetDateTime::now_utc().unix_timestamp() + RENEW_BEFORE_SECS
}
