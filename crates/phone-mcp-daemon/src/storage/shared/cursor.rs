//! A cursor identifies a position, never an authorization. The key is scoped
//! to the Readonly leaf. The exact grant (including its kind) is authenticated.
//! Do not expose global database positions, even for empty conversations.
use anyhow::{Result, ensure};
use phone_mcp_core::pqc::{
    aes256_gcm_open, aes256_gcm_seal, hex_decode, hex_encode, hkdf_sha384_aes256_key, random_bytes,
};
use zeroize::Zeroizing;

pub(super) struct Cursors(Zeroizing<[u8; 32]>);

// A previously ambiguous group post becomes visible when a marked post
// corroborates it. Several newly visible rows can share this first position.
#[derive(
    Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub(super) struct Position {
    pub visible: i64,
    pub row: i64,
}

impl Position {
    pub fn tail(row: i64) -> Self {
        Self { visible: row, row }
    }
}

impl Cursors {
    pub fn new(master: &[u8; 32], pin: &[u8; 48]) -> Result<Self> {
        Ok(Self(hkdf_sha384_aes256_key(
            master,
            pin,
            b"phone-mcp:v1:shared-cursor",
        )?))
    }

    pub fn encode(&self, grant: &str, position: Position) -> Result<String> {
        let nonce = random_bytes::<12>()?;
        let mut buf = [0; 16];
        buf[..8].copy_from_slice(&position.visible.to_be_bytes());
        buf[8..].copy_from_slice(&position.row.to_be_bytes());
        let sealed = aes256_gcm_seal(&self.0, &nonce, grant.as_bytes(), &buf)?;
        Ok(hex_encode(&[&nonce[..], &sealed].concat()))
    }

    pub fn decode(&self, grant: &str, cursor: &str) -> Result<Position> {
        ensure!(
            cursor.len() == 88 && cursor.bytes().all(|b| b.is_ascii_hexdigit()),
            "invalid cursor"
        );
        let bytes = hex_decode(cursor)?;
        let (nonce, body) = bytes.split_at(12);
        let buf = aes256_gcm_open(&self.0, nonce.try_into()?, grant.as_bytes(), body)?;
        ensure!(buf.len() == 16, "invalid position");
        Ok(Position {
            visible: i64::from_be_bytes(buf[..8].try_into()?),
            row: i64::from_be_bytes(buf[8..].try_into()?),
        })
    }
}
