use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use aws_lc_rs::{
    aead::{AES_256_GCM, Aad, LessSafeKey, Nonce, UnboundKey},
    digest, hkdf, hmac,
    kem::{Ciphertext, DecapsulationKey, EncapsulationKey, ML_KEM_1024},
    rand::{SecureRandom, SystemRandom},
    signature::{ML_DSA_87, UnparsedPublicKey},
};
use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ML_DSA_87, PublicKeyData, SignatureAlgorithm,
    SigningKey,
};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, Error as RustlsError, RootCertStore,
    ServerConfig, SignatureScheme,
    client::{
        WebPkiServerVerifier,
        danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    },
    crypto::{CryptoProvider, aws_lc_rs as rustls_aws_lc},
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    server::WebPkiClientVerifier,
};
use serde::{Deserialize, Serialize};
use time::{Duration, OffsetDateTime};
use zeroize::Zeroizing;

use crate::config::AllowedClients;
use crate::types::{ClientRole, TlsSessionAuth};

pub const EXPORTER_LABEL_ACT: &[u8] = b"EXPORTER-phone-mcp-act-v1";
pub const HEADER_ACT_TS: &str = "x-phone-mcp-ts";
pub const HEADER_ACT_NONCE: &str = "x-phone-mcp-nonce";
pub const HEADER_ACT_SIG: &str = "x-phone-mcp-sig";
pub const ACT_MAX_BODY_BYTES: usize = 256 * 1024;
pub const ACT_MAX_CLOCK_SKEW_SECS: i64 = 30;
pub const PQC_KEX_NAME: &str = "SECP384R1MLKEM1024";
pub const PQC_SIG_NAME: &str = "ML-DSA-87";
pub const PQC_CIPHER_NAME: &str = "TLS13_AES_256_GCM_SHA384";

pub fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn hex_decode(hex_str: &str) -> Result<Vec<u8>> {
    let clean: String = hex_str
        .chars()
        .filter(|c| !c.is_whitespace() && *c != ':' && *c != '-')
        .collect();
    if !clean.len().is_multiple_of(2) {
        bail!("hex string must have even length");
    }
    let mut out = Vec::with_capacity(clean.len() / 2);
    let bytes = clean.as_bytes();
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0])?;
        let lo = hex_nibble(pair[1])?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => bail!("invalid hex byte 0x{b:02x}"),
    }
}

pub fn sha384(data: &[u8]) -> [u8; 48] {
    let d = digest::digest(&digest::SHA384, data);
    let mut out = [0u8; 48];
    out.copy_from_slice(d.as_ref());
    out
}

pub fn sha384_hex(data: &[u8]) -> String {
    hex_encode(&sha384(data))
}

pub fn format_sas(fp: &[u8; 48]) -> String {
    let hex = hex_encode(fp);
    let short = &hex[..32];
    short
        .as_bytes()
        .chunks(4)
        .map(|c| std::str::from_utf8(c).unwrap_or(""))
        .collect::<Vec<_>>()
        .join("-")
        .to_ascii_uppercase()
}

pub fn random_bytes<const N: usize>() -> Result<Zeroizing<[u8; N]>> {
    let mut buf = Zeroizing::new([0u8; N]);
    SystemRandom::new()
        .fill(buf.as_mut())
        .map_err(|_| anyhow!("SystemRandom::fill failed"))?;
    Ok(buf)
}

/// Length-prefixed multi-part HMAC-SHA384 to prevent concatenation ambiguity.
pub fn hmac_sha384(key: &[u8], parts: &[&[u8]]) -> [u8; 48] {
    let hmac_key = hmac::Key::new(hmac::HMAC_SHA384, key);
    let mut ctx = hmac::Context::with_key(&hmac_key);
    for p in parts {
        ctx.update(&(p.len() as u64).to_be_bytes());
        ctx.update(p);
    }
    let tag = ctx.sign();
    let mut out = [0u8; 48];
    out.copy_from_slice(tag.as_ref());
    out
}

pub fn hkdf_sha384_aes256_key(
    master_key: &[u8],
    salt: &[u8],
    info: &[u8],
) -> Result<Zeroizing<[u8; 32]>> {
    let prk = hkdf::Salt::new(hkdf::HKDF_SHA384, salt).extract(master_key);
    let mut out = Zeroizing::new([0u8; 32]);
    prk.expand(&[info], &AES_256_GCM)
        .map_err(|_| anyhow!("HKDF-SHA384 expand failed"))?
        .fill(out.as_mut())
        .map_err(|_| anyhow!("HKDF-SHA384 fill failed"))?;
    Ok(out)
}

pub fn aes256_gcm_seal(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    plaintext: &[u8],
) -> Result<Vec<u8>> {
    let sealing_key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("AES-256-GCM key init failed"))?,
    );
    let mut buf = Vec::with_capacity(plaintext.len() + AES_256_GCM.tag_len());
    buf.extend_from_slice(plaintext);
    sealing_key
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| anyhow!("AES-256-GCM seal failed"))?;
    Ok(buf)
}

pub fn aes256_gcm_open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    ciphertext_and_tag: &[u8],
) -> Result<Vec<u8>> {
    if ciphertext_and_tag.len() < AES_256_GCM.tag_len() {
        bail!("ciphertext shorter than 16-byte GCM tag");
    }
    let opening_key = LessSafeKey::new(
        UnboundKey::new(&AES_256_GCM, key).map_err(|_| anyhow!("AES-256-GCM key init failed"))?,
    );
    let mut buf = ciphertext_and_tag.to_vec();
    let plain = opening_key
        .open_in_place(
            Nonce::assume_unique_for_key(*nonce),
            Aad::from(aad),
            &mut buf,
        )
        .map_err(|_| anyhow!("AES-256-GCM authentication failed"))?;
    Ok(plain.to_vec())
}

/// Only set permissions on newly created directories. A caller may choose an
/// existing shared directory for output, e.g. an encrypted backup capsule.
pub fn create_private_dir_all(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("create directory {}", dir.display()))
}

/// Publish a complete file atomically. Each writer has its own same-directory
/// temporary file (0600 on Unix), removed on error by NamedTempFile.
pub fn write_secret_file(path: &Path, content: &[u8]) -> Result<()> {
    use std::io::Write;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    create_private_dir_all(parent)?;
    let mut output = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create private file in {}", parent.display()))?;
    output.write_all(content)?;
    output.as_file().sync_all()?;
    output
        .persist(path)
        .with_context(|| format!("publish {}", path.display()))?;
    Ok(())
}

/// Use only the project's hybrid key exchange and TLS 1.3 cipher suite.
pub fn cnsa2_crypto_provider() -> Arc<CryptoProvider> {
    let mut provider = rustls_aws_lc::default_provider();
    provider.kx_groups = vec![rustls_aws_lc::kx_group::SECP384R1MLKEM1024];
    provider.cipher_suites = vec![rustls_aws_lc::cipher_suite::TLS13_AES_256_GCM_SHA384];
    Arc::new(provider)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CaMetadata {
    pub cn: String,
    pub validity_days: u32,
}

#[derive(Clone)]
pub struct CaBundle {
    pub ca_cert_pem: String,
    pub ca_key_pem: Zeroizing<String>,
    pub ca_meta: CaMetadata,
    pub ca_cert_sha384: String,
}

fn build_ca_params(meta: &CaMetadata) -> Result<CertificateParams> {
    let mut params = CertificateParams::new(Vec::<String>::new())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, &meta.cn);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(i64::from(meta.validity_days));
    Ok(params)
}

pub fn generate_root_ca(cn: &str, validity_days: u32) -> Result<CaBundle> {
    let ca_meta = CaMetadata {
        cn: cn.to_string(),
        validity_days,
    };
    let ca_params = build_ca_params(&ca_meta)?;
    let ca_key = KeyPair::generate_for(&PKCS_ML_DSA_87)?;
    let ca_cert = ca_params.self_signed(&ca_key)?;
    let ca_cert_sha384 = sha384_hex(ca_cert.der().as_ref());
    Ok(CaBundle {
        ca_cert_pem: ca_cert.pem(),
        ca_key_pem: Zeroizing::new(ca_key.serialize_pem()),
        ca_meta,
        ca_cert_sha384,
    })
}

fn load_ca_issuer(ca_key_pem: &str, ca_meta: &CaMetadata) -> Result<Issuer<'static, KeyPair>> {
    let ca_key = KeyPair::from_pem(ca_key_pem).context("failed to parse ML-DSA-87 CA key PEM")?;
    if ca_key.algorithm() != &PKCS_ML_DSA_87 {
        bail!("CA key must use ML-DSA-87");
    }
    let ca_params = build_ca_params(ca_meta)?;
    Ok(Issuer::new(ca_params, ca_key))
}

/// On-device ML-DSA-87 Server CSR with cryptographic ML-DSA-87 proof-of-possession.
/// Avoids `x509-parser`/`ring` classical-only CSR verification while keeping server private key strictly on `cas`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerCsr {
    pub version: u32,
    pub alg: String,
    pub cn: String,
    pub sans: Vec<String>,
    pub public_key_b64: String,
    pub pop_sig_b64: String,
}

fn csr_pop_transcript(cn: &str, sans: &[String], raw_pubkey: &[u8]) -> Vec<u8> {
    let mut t = Vec::with_capacity(64 + raw_pubkey.len());
    t.extend_from_slice(b"phone-mcp-mldsa87-csr-v1\0");
    t.extend_from_slice(&(cn.len() as u32).to_be_bytes());
    t.extend_from_slice(cn.as_bytes());
    t.extend_from_slice(&(sans.len() as u32).to_be_bytes());
    for san in sans {
        t.extend_from_slice(&(san.len() as u32).to_be_bytes());
        t.extend_from_slice(san.as_bytes());
    }
    t.extend_from_slice(&(raw_pubkey.len() as u32).to_be_bytes());
    t.extend_from_slice(raw_pubkey);
    t
}

struct MlDsa87PublicKey(Vec<u8>);

impl PublicKeyData for MlDsa87PublicKey {
    fn der_bytes(&self) -> &[u8] {
        &self.0
    }

    fn algorithm(&self) -> &'static SignatureAlgorithm {
        &PKCS_ML_DSA_87
    }
}

pub fn generate_server_key_and_csr(
    cn: &str,
    sans: &[String],
) -> Result<(Zeroizing<String>, ServerCsr)> {
    let kp = KeyPair::generate_for(&PKCS_ML_DSA_87)?;
    let pub_raw = kp.public_key_raw().to_vec();
    let transcript = csr_pop_transcript(cn, sans, &pub_raw);
    let pop_sig = kp
        .sign(&transcript)
        .context("failed to sign ML-DSA-87 CSR proof-of-possession")?;
    let csr = ServerCsr {
        version: 1,
        alg: PQC_SIG_NAME.to_string(),
        cn: cn.to_string(),
        sans: sans.to_vec(),
        public_key_b64: B64.encode(&pub_raw),
        pop_sig_b64: B64.encode(&pop_sig),
    };
    Ok((Zeroizing::new(kp.serialize_pem()), csr))
}

pub fn verify_and_sign_server_csr(
    csr: &ServerCsr,
    ca_key_pem: &str,
    ca_meta: &CaMetadata,
    validity_days: u32,
) -> Result<(String, String)> {
    if csr.version != 1 {
        bail!("unsupported CSR version {}", csr.version);
    }
    if csr.alg != PQC_SIG_NAME {
        bail!(
            "unsupported CSR algorithm '{}' (expected ML-DSA-87)",
            csr.alg
        );
    }
    if csr.sans.is_empty() {
        bail!("CSR must include at least one SAN");
    }
    let pub_raw = B64
        .decode(csr.public_key_b64.trim())
        .context("invalid CSR public_key_b64")?;
    let pop_sig = B64
        .decode(csr.pop_sig_b64.trim())
        .context("invalid CSR pop_sig_b64")?;
    let transcript = csr_pop_transcript(&csr.cn, &csr.sans, &pub_raw);
    UnparsedPublicKey::new(&ML_DSA_87, &pub_raw)
        .verify(&transcript, &pop_sig)
        .map_err(|_| anyhow!("ML-DSA-87 CSR proof-of-possession signature verification failed"))?;

    let issuer = load_ca_issuer(ca_key_pem, ca_meta)?;
    let mut srv_params = CertificateParams::new(csr.sans.clone())?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, &csr.cn);
    srv_params.distinguished_name = dn;
    srv_params.is_ca = IsCa::NoCa;
    srv_params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    srv_params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let now = OffsetDateTime::now_utc();
    srv_params.not_before = now - Duration::minutes(5);
    srv_params.not_after = now + Duration::days(i64::from(validity_days));

    let cert = srv_params.signed_by(&MlDsa87PublicKey(pub_raw), &issuer)?;
    let fp_hex = sha384_hex(cert.der().as_ref());
    Ok((cert.pem(), fp_hex))
}

pub fn issue_client_cert(
    label: &str,
    role: ClientRole,
    ca_key_pem: &str,
    ca_meta: &CaMetadata,
    validity_days: u32,
) -> Result<(String, Zeroizing<String>, String)> {
    let key = KeyPair::generate_for(&PKCS_ML_DSA_87)?;
    let (cert, pin) = sign_client_key(label, role, &key, ca_key_pem, ca_meta, validity_days)?;
    Ok((cert, Zeroizing::new(key.serialize_pem()), pin))
}

/// Public enrollment request. A client key is generated and retained on its own host.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClientCsr {
    pub label: String,
    pub role: ClientRole,
    public_key_b64: String,
    pop_sig_b64: String,
}

fn client_csr_transcript(label: &str, role: ClientRole, public_key: &[u8]) -> Vec<u8> {
    let mut msg = b"phone-mcp-client-csr-v1\0".to_vec();
    msg.extend_from_slice(&csr_pop_transcript(label, &[role.to_string()], public_key));
    msg
}

pub fn generate_client_csr(
    label: &str,
    role: ClientRole,
) -> Result<(Zeroizing<String>, ClientCsr)> {
    let key = KeyPair::generate_for(&PKCS_ML_DSA_87)?;
    Ok((
        Zeroizing::new(key.serialize_pem()),
        ClientCsr::sign(label, role, &key)?,
    ))
}

impl ClientCsr {
    /// Bind a new label to an existing role key without exporting the private key.
    pub fn for_existing_key(label: &str, role: ClientRole, key_pem: &str) -> Result<Self> {
        Self::sign(label, role, &KeyPair::from_pem(key_pem)?)
    }

    fn sign(label: &str, role: ClientRole, key: &KeyPair) -> Result<Self> {
        let public = key.public_key_raw();
        let proof = key.sign(&client_csr_transcript(label, role, public))?;
        Ok(Self {
            label: label.to_owned(),
            role,
            public_key_b64: B64.encode(public),
            pop_sig_b64: B64.encode(proof),
        })
    }

    /// Compare with a certificate whose exact SHA-384 pin was already checked.
    pub fn matches_leaf_key(&self, pem: &[u8]) -> Result<bool> {
        let certs = load_certs_pem(pem)?;
        let (_, cert) = x509_parser::parse_x509_certificate(certs[0].as_ref())?;
        Ok(cert.public_key().subject_public_key.data.as_ref()
            == B64.decode(&self.public_key_b64)?)
    }
}

/// Both identity and privilege must be selected by the CA operator.
pub fn approve_client_csr(
    csr: &ClientCsr,
    label: &str,
    role: ClientRole,
    ca_key_pem: &str,
    ca_meta: &CaMetadata,
    validity_days: u32,
) -> Result<(String, String)> {
    if csr.role != role || csr.label != label {
        bail!("request does not match the approved client identity and role");
    }
    let public = B64.decode(&csr.public_key_b64)?;
    let proof = B64.decode(&csr.pop_sig_b64)?;
    let transcript = client_csr_transcript(label, role, &public);
    UnparsedPublicKey::new(&ML_DSA_87, &public)
        .verify(&transcript, &proof)
        .map_err(|_| anyhow!("invalid client CSR proof of possession"))?;
    sign_client_key(
        label,
        role,
        &MlDsa87PublicKey(public),
        ca_key_pem,
        ca_meta,
        validity_days,
    )
}

fn sign_client_key(
    label: &str,
    role: ClientRole,
    key: &impl PublicKeyData,
    ca_key_pem: &str,
    ca_meta: &CaMetadata,
    validity_days: u32,
) -> Result<(String, String)> {
    let issuer = load_ca_issuer(ca_key_pem, ca_meta)?;
    let san = format!("{label}.phone-mcp.internal");
    let mut params = CertificateParams::new(vec![san])?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, label);
    dn.push(DnType::OrganizationalUnitName, format!("role:{role}"));
    params.distinguished_name = dn;
    params.is_ca = IsCa::NoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    let now = OffsetDateTime::now_utc();
    params.not_before = now - Duration::minutes(5);
    params.not_after = now + Duration::days(i64::from(validity_days));

    let cert = params.signed_by(key, &issuer)?;
    let fp_hex = sha384_hex(cert.der().as_ref());
    Ok((cert.pem(), fp_hex))
}

pub fn load_certs_pem(pem_bytes: &[u8]) -> Result<Vec<CertificateDer<'static>>> {
    let certs: Result<Vec<_>, _> = CertificateDer::pem_slice_iter(pem_bytes).collect();
    let certs = certs.context("failed to parse PEM certificate chain")?;
    if certs.is_empty() {
        bail!("PEM input contained zero certificates");
    }
    Ok(certs)
}

pub fn load_private_key_pem(pem_bytes: &[u8]) -> Result<PrivateKeyDer<'static>> {
    PrivateKeyDer::from_pem_slice(pem_bytes).context("failed to parse PEM private key")
}

pub fn build_server_tls_config(
    ca_cert_pem: &[u8],
    server_cert_pem: &[u8],
    server_key_pem: &[u8],
) -> Result<Arc<ServerConfig>> {
    let provider = cnsa2_crypto_provider();
    let ca_certs = load_certs_pem(ca_cert_pem)?;
    let mut root_store = RootCertStore::empty();
    for c in ca_certs {
        root_store.add(c)?;
    }
    let client_verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(root_store), provider.clone())
            .build()
            .context("failed to build ML-DSA-87 WebPkiClientVerifier")?;

    let server_certs = load_certs_pem(server_cert_pem)?;
    let server_key = load_private_key_pem(server_key_pem)?;

    let mut cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(client_verifier)
        .with_single_cert(server_certs, server_key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

#[derive(Debug)]
struct PinnedServerCertVerifier {
    inner: Arc<WebPkiServerVerifier>,
    expected_sha384: [u8; 48],
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, RustlsError> {
        let actual = sha384(end_entity.as_ref());
        if actual != self.expected_sha384 {
            return Err(RustlsError::InvalidCertificate(CertificateError::Other(
                rustls::OtherError(Arc::new(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!(
                        "server certificate SHA-384 pin mismatch (got {}..)",
                        &hex_encode(&actual)[..16]
                    ),
                ))),
            )));
        }
        self.inner
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

pub fn build_client_tls_config(
    ca_cert_pem: &[u8],
    client_cert_pem: &[u8],
    client_key_pem: &[u8],
    pinned_server_sha384: [u8; 48],
) -> Result<Arc<ClientConfig>> {
    let provider = cnsa2_crypto_provider();
    let ca_certs = load_certs_pem(ca_cert_pem)?;
    let mut root_store = RootCertStore::empty();
    for c in ca_certs {
        root_store.add(c)?;
    }
    let root_store = Arc::new(root_store);
    let client_certs = load_certs_pem(client_cert_pem)?;
    let client_key = load_private_key_pem(client_key_pem)?;

    // The pin supplements webpki's chain, validity and server-name checks.
    let inner = WebPkiServerVerifier::builder_with_provider(root_store, provider.clone())
        .build()
        .context("failed to build WebPkiServerVerifier")?;
    let verifier = Arc::new(PinnedServerCertVerifier {
        inner,
        expected_sha384: pinned_server_sha384,
    });
    let mut cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(client_certs, client_key)?;
    cfg.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(Arc::new(cfg))
}

pub fn parse_sha384_hex(hex_str: &str) -> Result<[u8; 48]> {
    let bytes = hex_decode(hex_str)?;
    if bytes.len() != 48 {
        bail!("expected 48-byte SHA-384 hex, got {} bytes", bytes.len());
    }
    let mut out = [0u8; 48];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub fn extract_server_session_auth(
    conn: &rustls::ServerConnection,
    allowlist: &AllowedClients,
) -> Result<TlsSessionAuth> {
    let suite = conn
        .negotiated_cipher_suite()
        .ok_or_else(|| anyhow!("TLS handshake missing negotiated cipher suite"))?
        .suite();
    if suite != rustls::CipherSuite::TLS13_AES_256_GCM_SHA384 {
        bail!("unexpected cipher suite {suite:?}; CNSA 2.0 requires TLS13_AES_256_GCM_SHA384");
    }
    let kx = conn
        .negotiated_key_exchange_group()
        .ok_or_else(|| anyhow!("TLS handshake missing negotiated KX group"))?
        .name();
    if kx != rustls::NamedGroup::secp384r1MLKEM1024 {
        bail!("unexpected KX group {kx:?}; required SECP384R1MLKEM1024");
    }
    let certs = conn
        .peer_certificates()
        .ok_or_else(|| anyhow!("missing mTLS client certificate"))?;
    let leaf = certs
        .first()
        .ok_or_else(|| anyhow!("empty mTLS client certificate chain"))?;
    let fp = sha384(leaf.as_ref());
    let entry = allowlist.find_by_sha384(&fp).ok_or_else(|| {
        anyhow!(
            "client certificate SHA-384 {}.. not in allowlist",
            &hex_encode(&fp)[..16]
        )
    })?;

    let mut exporter_key = Zeroizing::new([0u8; 32]);
    conn.export_keying_material(exporter_key.as_mut(), EXPORTER_LABEL_ACT, None)
        .map_err(|e| anyhow!("server export_keying_material failed: {e}"))?;

    Ok(TlsSessionAuth {
        identity_scope: entry.scope().to_owned(),
        cert_sha384: fp,
        cert_sha384_hex: hex_encode(&fp),
        client_cert_der: leaf.as_ref().to_vec(),
        role: entry.role,
        client_label: entry.label.clone(),
        exporter_key,
    })
}

pub fn export_client_keying_material(
    conn: &rustls::ClientConnection,
) -> Result<Zeroizing<[u8; 32]>> {
    let mut exporter_key = Zeroizing::new([0u8; 32]);
    conn.export_keying_material(exporter_key.as_mut(), EXPORTER_LABEL_ACT, None)
        .map_err(|e| anyhow!("client export_keying_material failed: {e}"))?;
    Ok(exporter_key)
}

// ---------------------------------------------------------------------------
// Phase 2: Channel-Bound Detached ML-DSA-87 Request Signing (/mcp/act)
// ---------------------------------------------------------------------------

pub fn generate_act_nonce() -> Result<String> {
    let bytes = random_bytes::<16>()?;
    Ok(hex_encode(bytes.as_ref()))
}

pub fn validate_act_nonce(nonce: &str) -> Result<()> {
    if nonce.len() != 32
        || !nonce
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        bail!("invalid X-Phone-Mcp-Nonce (expected 32 lowercase hex chars)");
    }
    Ok(())
}

/// Canonical SHA-384 transcript over length-prefixed (`u32_be`) fields binding
/// an `/mcp/act` HTTP request to the active PQC TLS 1.3 session (`exporter_key_32b`).
#[allow(clippy::too_many_arguments)]
pub fn build_act_transcript(
    method: &str,
    path: &str,
    query: &str,
    mcp_session_id: &str,
    ts: i64,
    nonce: &str,
    exporter_key_32b: &[u8; 32],
    body_sha384_48b: &[u8; 48],
) -> [u8; 48] {
    let method_upper = method.to_ascii_uppercase();
    let ts_str = ts.to_string();
    let fields: [&[u8]; 9] = [
        b"phone-mcp-act-v1",
        method_upper.as_bytes(),
        path.as_bytes(),
        query.as_bytes(),
        mcp_session_id.as_bytes(),
        ts_str.as_bytes(),
        nonce.as_bytes(),
        exporter_key_32b.as_slice(),
        body_sha384_48b.as_slice(),
    ];
    let mut ctx = digest::Context::new(&digest::SHA384);
    for f in fields {
        ctx.update(&(f.len() as u32).to_be_bytes());
        ctx.update(f);
    }
    let d = ctx.finish();
    let mut out = [0u8; 48];
    out.copy_from_slice(d.as_ref());
    out
}

/// Reusable ML-DSA-87 signer parsed once from client private key PEM.
pub struct ActRequestSigner {
    key_pair: KeyPair,
}

impl ActRequestSigner {
    pub fn from_pem(client_key_pem: &str) -> Result<Self> {
        let key_pair = KeyPair::from_pem(client_key_pem)
            .context("failed to parse ML-DSA-87 client key PEM")?;
        if key_pair.algorithm() != &PKCS_ML_DSA_87 {
            bail!("act request signer requires an ML-DSA-87 private key");
        }
        Ok(Self { key_pair })
    }

    pub fn sign_transcript(&self, transcript: &[u8; 48]) -> Result<String> {
        let sig = self
            .key_pair
            .sign(transcript)
            .context("ML-DSA-87 act request signing failed")?;
        Ok(B64.encode(&sig))
    }
}

/// Signs a canonical `/mcp/act` transcript with an ML-DSA-87 client private key PEM, returning base64 signature.
pub fn sign_act_request(client_key_pem: &str, transcript: &[u8; 48]) -> Result<String> {
    ActRequestSigner::from_pem(client_key_pem)?.sign_transcript(transcript)
}

/// Verifies a detached base64 ML-DSA-87 signature directly against the peer's verified mTLS X.509 leaf DER.
pub fn verify_act_request(
    client_cert_der: &[u8],
    transcript: &[u8; 48],
    sig_b64: &str,
) -> Result<()> {
    let sig_bytes = B64
        .decode(sig_b64.trim())
        .context("invalid base64 in X-Phone-Mcp-Sig")?;
    let cert = CertificateDer::from(client_cert_der);
    let end_entity = webpki::EndEntityCert::try_from(&cert)
        .map_err(|e| anyhow!("invalid client X.509 leaf DER: {e:?}"))?;
    end_entity
        .verify_signature(webpki::aws_lc_rs::ML_DSA_87, transcript, &sig_bytes)
        .map_err(|e| anyhow!("ML-DSA-87 detached request signature verification failed: {e:?}"))
}

// ---------------------------------------------------------------------------
// ML-KEM-1024 Offline Master-Key Backup (FIPS 203 Category 5)
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct MlKem1024Keypair {
    pub public_key_b64: String,
    pub secret_key_b64: Zeroizing<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MlKem1024BackupCapsule {
    pub version: u32,
    pub alg: String,
    pub kem_ciphertext_b64: String,
    pub salt_b64: String,
    pub nonce_b64: String,
    pub wrapped_key_b64: String,
    pub key_sha384_prefix: String,
}

pub fn generate_mlkem1024_backup_keypair() -> Result<MlKem1024Keypair> {
    let dk = DecapsulationKey::generate(&ML_KEM_1024)
        .map_err(|_| anyhow!("ML-KEM-1024 key generation failed"))?;
    let ek = dk
        .encapsulation_key()
        .map_err(|_| anyhow!("ML-KEM-1024 encapsulation key extraction failed"))?;
    let ek_bytes = ek
        .key_bytes()
        .map_err(|_| anyhow!("ML-KEM-1024 public key serialization failed"))?;
    let dk_bytes = dk
        .key_bytes()
        .map_err(|_| anyhow!("ML-KEM-1024 secret key serialization failed"))?;
    Ok(MlKem1024Keypair {
        public_key_b64: B64.encode(ek_bytes.as_ref()),
        secret_key_b64: Zeroizing::new(B64.encode(dk_bytes.as_ref())),
    })
}

pub fn wrap_master_key_mlkem1024(
    recipient_pub_b64: &str,
    master_key: &[u8; 32],
) -> Result<MlKem1024BackupCapsule> {
    let pub_bytes = B64
        .decode(recipient_pub_b64.trim())
        .context("invalid ML-KEM-1024 public key base64")?;
    let ek = EncapsulationKey::new(&ML_KEM_1024, &pub_bytes)
        .map_err(|_| anyhow!("invalid ML-KEM-1024 encapsulation key"))?;
    let (ct, shared_secret) = ek
        .encapsulate()
        .map_err(|_| anyhow!("ML-KEM-1024 encapsulate failed"))?;
    let salt = random_bytes::<32>()?;
    let nonce = random_bytes::<12>()?;
    let wrap_key = hkdf_sha384_aes256_key(
        shared_secret.as_ref(),
        salt.as_ref(),
        b"phone-mcp:v1:mlkem1024-master-key-wrap",
    )?;
    let ct_hash = sha384(ct.as_ref());
    let wrapped = aes256_gcm_seal(&wrap_key, &nonce, &ct_hash, master_key)?;
    Ok(MlKem1024BackupCapsule {
        version: 1,
        alg: "ML-KEM-1024+HKDF-SHA384+AES-256-GCM".to_string(),
        kem_ciphertext_b64: B64.encode(ct.as_ref()),
        salt_b64: B64.encode(salt.as_ref()),
        nonce_b64: B64.encode(nonce.as_ref()),
        wrapped_key_b64: B64.encode(&wrapped),
        key_sha384_prefix: sha384_hex(master_key)[..16].to_string(),
    })
}

pub fn unwrap_master_key_mlkem1024(
    secret_key_b64: &str,
    capsule: &MlKem1024BackupCapsule,
) -> Result<Zeroizing<[u8; 32]>> {
    if capsule.version != 1 {
        bail!(
            "unsupported ML-KEM backup capsule version {}",
            capsule.version
        );
    }
    let sk_bytes = Zeroizing::new(
        B64.decode(secret_key_b64.trim())
            .context("invalid ML-KEM-1024 secret key base64")?,
    );
    let dk = DecapsulationKey::new(&ML_KEM_1024, &sk_bytes)
        .map_err(|_| anyhow!("invalid ML-KEM-1024 decapsulation key"))?;
    let ct_bytes = B64
        .decode(capsule.kem_ciphertext_b64.trim())
        .context("invalid kem_ciphertext_b64")?;
    let salt = B64
        .decode(capsule.salt_b64.trim())
        .context("invalid salt_b64")?;
    let nonce_vec = B64
        .decode(capsule.nonce_b64.trim())
        .context("invalid nonce_b64")?;
    let wrapped = B64
        .decode(capsule.wrapped_key_b64.trim())
        .context("invalid wrapped_key_b64")?;
    let nonce: [u8; 12] = nonce_vec
        .try_into()
        .map_err(|_| anyhow!("invalid 12-byte nonce in capsule"))?;
    let shared_secret = dk
        .decapsulate(Ciphertext::from(ct_bytes.as_slice()))
        .map_err(|_| anyhow!("ML-KEM-1024 decapsulate failed"))?;
    let wrap_key = hkdf_sha384_aes256_key(
        shared_secret.as_ref(),
        &salt,
        b"phone-mcp:v1:mlkem1024-master-key-wrap",
    )?;
    let ct_hash = sha384(&ct_bytes);
    let plain = aes256_gcm_open(&wrap_key, &nonce, &ct_hash, &wrapped)?;
    let key_arr: [u8; 32] = plain
        .try_into()
        .map_err(|_| anyhow!("unwrapped master key is not 32 bytes"))?;
    let key = Zeroizing::new(key_arr);
    if sha384_hex(key.as_ref())[..16] != capsule.key_sha384_prefix {
        bail!("unwrapped master key SHA-384 prefix mismatch");
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AllowedClients;
    use tokio_rustls::{TlsAcceptor, TlsConnector};

    #[cfg(unix)]
    #[test]
    fn private_writes_preserve_existing_directory_and_replace_files_atomically() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let shared = dir.path().join("exports");
        fs::create_dir(&shared).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o750)).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let output = shared.join("backup.json");
        write_secret_file(&output, b"old").unwrap();
        write_secret_file(&output, b"new").unwrap();
        assert_eq!(fs::read(&output).unwrap(), b"new");
        assert_eq!((mode(&shared), mode(&output)), (0o750, 0o600));

        let pki = dir.path().join("pki");
        write_secret_file(&pki.join("client.key"), b"test").unwrap();
        assert_eq!(mode(&pki), 0o700);
        assert!(write_secret_file(&pki, b"invalid destination").is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn mlkem1024_master_key_backup_roundtrip() {
        let kp = generate_mlkem1024_backup_keypair().unwrap();
        let master_key = random_bytes::<32>().unwrap();
        let capsule = wrap_master_key_mlkem1024(&kp.public_key_b64, &master_key).unwrap();
        let recovered = unwrap_master_key_mlkem1024(&kp.secret_key_b64, &capsule).unwrap();
        assert_eq!(recovered.as_ref(), master_key.as_ref());

        // Tampered ciphertext must fail authentication
        let mut tampered = capsule.clone();
        let mut ct = B64.decode(&tampered.wrapped_key_b64).unwrap();
        ct[0] ^= 0xff;
        tampered.wrapped_key_b64 = B64.encode(ct);
        assert!(unwrap_master_key_mlkem1024(&kp.secret_key_b64, &tampered).is_err());
    }

    #[tokio::test]
    async fn mldsa87_csr_reload_ca_and_cnsa2_mtls_handshake() {
        let ca = generate_root_ca("Test Phone-MCP ML-DSA-87 Root CA", 365).unwrap();
        let (srv_key_pem, csr) = generate_server_key_and_csr(
            "cas.phone-mcp.internal",
            &["cas.phone-mcp.internal".into(), "localhost".into()],
        )
        .unwrap();
        let (srv_cert_pem, srv_fp_hex) =
            verify_and_sign_server_csr(&csr, &ca.ca_key_pem, &ca.ca_meta, 180).unwrap();
        let (cli_cert_pem, cli_key_pem, cli_fp_hex) = issue_client_cert(
            "client-readonly",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            90,
        )
        .unwrap();

        let mut allowlist = AllowedClients::default();
        allowlist.add_pair(
            "client",
            &cli_fp_hex,
            &"aa".repeat(48),
            Default::default(),
            None,
            None,
        );

        let srv_cfg = build_server_tls_config(
            ca.ca_cert_pem.as_bytes(),
            srv_cert_pem.as_bytes(),
            srv_key_pem.as_bytes(),
        )
        .unwrap();
        let srv_pin = parse_sha384_hex(&srv_fp_hex).unwrap();
        let cli_cfg = build_client_tls_config(
            ca.ca_cert_pem.as_bytes(),
            cli_cert_pem.as_bytes(),
            cli_key_pem.as_bytes(),
            srv_pin,
        )
        .unwrap();

        let (srv_io, cli_io) = tokio::io::duplex(64 * 1024);
        let acceptor = TlsAcceptor::from(srv_cfg);
        let connector = TlsConnector::from(cli_cfg);

        let srv_task = tokio::spawn(async move {
            let tls = acceptor.accept(srv_io).await.unwrap();
            extract_server_session_auth(tls.get_ref().1, &allowlist).unwrap()
        });

        let sni = ServerName::try_from("cas.phone-mcp.internal").unwrap();
        let cli_tls = connector.connect(sni, cli_io).await.unwrap();
        let cli_exporter = export_client_keying_material(cli_tls.get_ref().1).unwrap();
        let srv_auth = srv_task.await.unwrap();

        assert_eq!(srv_auth.role, ClientRole::Readonly);
        assert_eq!(srv_auth.cert_sha384_hex, cli_fp_hex);
        assert_eq!(srv_auth.exporter_key.as_ref(), cli_exporter.as_ref());
        assert!(!srv_auth.client_cert_der.is_empty());
    }

    #[test]
    fn act_detached_mldsa87_roundtrip_and_full_field_tamper_rejection() {
        let ca = generate_root_ca("Act Sig Test CA", 365).unwrap();
        let (act_cert_pem, act_key_pem, _) = issue_client_cert(
            "client-act",
            ClientRole::Act,
            &ca.ca_key_pem,
            &ca.ca_meta,
            30,
        )
        .unwrap();
        let (ro_cert_pem, _, _) = issue_client_cert(
            "client-readonly",
            ClientRole::Readonly,
            &ca.ca_key_pem,
            &ca.ca_meta,
            90,
        )
        .unwrap();

        let act_cert_der = load_certs_pem(act_cert_pem.as_bytes()).unwrap()[0]
            .as_ref()
            .to_vec();
        let ro_cert_der = load_certs_pem(ro_cert_pem.as_bytes()).unwrap()[0]
            .as_ref()
            .to_vec();

        let method = "POST";
        let path = "/mcp/act";
        let query = "v=1";
        let sid = "sess-1234";
        let ts = 1_798_200_000i64;
        let nonce = generate_act_nonce().unwrap();
        validate_act_nonce(&nonce).unwrap();
        let exporter = [0xABu8; 32];
        let body_hash = sha384(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}");

        let transcript =
            build_act_transcript(method, path, query, sid, ts, &nonce, &exporter, &body_hash);
        let sig_b64 = sign_act_request(&act_key_pem, &transcript).unwrap();

        // Valid signature passes (and method case normalization works)
        verify_act_request(&act_cert_der, &transcript, &sig_b64).unwrap();
        let lower_method =
            build_act_transcript("post", path, query, sid, ts, &nonce, &exporter, &body_hash);
        assert_eq!(transcript, lower_method);

        // Wrong client cert fails
        assert!(verify_act_request(&ro_cert_der, &transcript, &sig_b64).is_err());

        // Tamper every single field in the canonical transcript -> MUST fail
        let bad_method =
            build_act_transcript("GET", path, query, sid, ts, &nonce, &exporter, &body_hash);
        assert!(verify_act_request(&act_cert_der, &bad_method, &sig_b64).is_err());

        let bad_path = build_act_transcript(
            method,
            "/mcp/readonly",
            query,
            sid,
            ts,
            &nonce,
            &exporter,
            &body_hash,
        );
        assert!(verify_act_request(&act_cert_der, &bad_path, &sig_b64).is_err());

        let bad_query =
            build_act_transcript(method, path, "v=2", sid, ts, &nonce, &exporter, &body_hash);
        assert!(verify_act_request(&act_cert_der, &bad_query, &sig_b64).is_err());

        let bad_sid = build_act_transcript(
            method,
            path,
            query,
            "sess-9999",
            ts,
            &nonce,
            &exporter,
            &body_hash,
        );
        assert!(verify_act_request(&act_cert_der, &bad_sid, &sig_b64).is_err());

        let bad_ts = build_act_transcript(
            method,
            path,
            query,
            sid,
            ts + 1,
            &nonce,
            &exporter,
            &body_hash,
        );
        assert!(verify_act_request(&act_cert_der, &bad_ts, &sig_b64).is_err());

        let bad_nonce = build_act_transcript(
            method,
            path,
            query,
            sid,
            ts,
            "00000000000000000000000000000000",
            &exporter,
            &body_hash,
        );
        assert!(verify_act_request(&act_cert_der, &bad_nonce, &sig_b64).is_err());

        let mut bad_exp = exporter;
        bad_exp[0] ^= 0x01;
        let bad_exporter_t =
            build_act_transcript(method, path, query, sid, ts, &nonce, &bad_exp, &body_hash);
        assert!(verify_act_request(&act_cert_der, &bad_exporter_t, &sig_b64).is_err());

        let mut bad_body = body_hash;
        bad_body[47] ^= 0x01;
        let bad_body_t =
            build_act_transcript(method, path, query, sid, ts, &nonce, &exporter, &bad_body);
        assert!(verify_act_request(&act_cert_der, &bad_body_t, &sig_b64).is_err());

        // Tampered signature fails
        let mut raw_sig = B64.decode(&sig_b64).unwrap();
        raw_sig[10] ^= 0xFF;
        assert!(verify_act_request(&act_cert_der, &transcript, &B64.encode(raw_sig)).is_err());
    }
}
