use anyhow::{Result, bail};
use http::{Request, header};
use std::net::SocketAddr;
use std::path::Path;
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

pub struct LocalAuth {
    authority: String,
    bearer: Zeroizing<String>,
}

impl LocalAuth {
    pub fn load(addr: SocketAddr, path: &Path) -> Result<Self> {
        if !addr.ip().is_loopback() {
            bail!("HTTP proxy requires a loopback address");
        }
        let file = std::fs::File::open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() > 4096 {
            bail!("expected a small regular token file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.mode() & 0o077 != 0 || meta.uid() != unsafe { libc::geteuid() } {
                bail!("token file must be owned by this user and private (chmod 600)");
            }
        }
        let raw = Zeroizing::new(std::io::read_to_string(file)?);
        let token = raw.trim_end();
        if token.len() != 64 || !token.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!("expected a 32-byte bearer token encoded as 64 hex digits");
        }
        Ok(Self {
            authority: addr.to_string(),
            bearer: Zeroizing::new(format!("Bearer {token}")),
        })
    }

    pub fn set_listener(&mut self, addr: SocketAddr) {
        self.authority = addr.to_string();
    }

    pub fn accepts<B>(&self, req: &Request<B>) -> bool {
        let headers = req.headers();
        let authority = req.uri().authority().map(|a| a.as_str());
        let host = headers.get(header::HOST);
        if headers.contains_key(header::ORIGIN)
            || headers.get_all(header::HOST).iter().count() > 1
            || (host.is_none() && authority.is_none())
            || host.is_some_and(|v| v.as_bytes() != self.authority.as_bytes())
            || authority.is_some_and(|v| v != self.authority)
            || headers.get_all(header::AUTHORIZATION).iter().count() != 1
        {
            return false;
        }
        headers
            .get(header::AUTHORIZATION)
            .is_some_and(|v| v.as_bytes().ct_eq(self.bearer.as_bytes()).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn loopback_rejects_untrusted_authorities_origins_and_tokens() {
        assert!(LocalAuth::load("0.0.0.0:80".parse().unwrap(), Path::new("unused")).is_err());
        let auth = LocalAuth {
            authority: "127.0.0.1:88".into(),
            bearer: Zeroizing::new("Bearer ok".into()),
        };
        let make = || {
            Request::builder()
                .header("Host", "127.0.0.1:88")
                .header("Authorization", "Bearer ok")
        };
        assert!(auth.accepts(&make().body(()).unwrap()));
        assert!(!auth.accepts(&make().header("Origin", "null").body(()).unwrap()));
        assert!(!auth.accepts(&make().uri("http://example.org/").body(()).unwrap()));
        assert!(!auth.accepts(&make().header("Host", "example.org").body(()).unwrap()));
        assert!(
            !auth.accepts(
                &make()
                    .header("Authorization", "Bearer ok")
                    .body(())
                    .unwrap()
            )
        );
        assert!(
            !auth.accepts(
                &Request::builder()
                    .header("Host", "127.0.0.1:88")
                    .body(())
                    .unwrap()
            )
        );
    }
}
