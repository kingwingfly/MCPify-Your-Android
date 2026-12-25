use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use tokio::sync::Mutex;
use tracing::{info, warn};

pub type VerifyFn = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// RAM-only 10-minute session unlock gate for `/mcp/act` using macOS LocalAuthentication
/// (Touch ID / Apple Watch / macOS login password).
pub struct BiometricGate {
    enabled: bool,
    ttl: Duration,
    unlocked_until: Mutex<Option<Instant>>,
    verifier: VerifyFn,
}

impl BiometricGate {
    pub fn new(enabled: bool, ttl: Duration) -> Self {
        Self::with_verifier(enabled, ttl, Arc::new(platform_authenticate))
    }

    pub fn with_verifier(enabled: bool, ttl: Duration, verifier: VerifyFn) -> Self {
        Self {
            enabled,
            ttl,
            unlocked_until: Mutex::new(None),
            verifier,
        }
    }

    pub async fn ensure_unlocked(&self, reason: &str) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        let mut guard = self.unlocked_until.lock().await;
        let now = Instant::now();
        if let Some(until) = *guard {
            if now < until {
                // Sliding idle window: keep session alive while actively used within TTL
                *guard = Some(now + self.ttl);
                return Ok(());
            }
        }

        let reason_owned = reason.to_string();
        let verifier = self.verifier.clone();
        tokio::task::spawn_blocking(move || verifier(&reason_owned))
            .await
            .map_err(|e| anyhow::anyhow!("biometric verifier task panicked: {e}"))??;

        let next_until = Instant::now() + self.ttl;
        *guard = Some(next_until);
        info!(ttl_secs = self.ttl.as_secs(), "biometric /mcp/act session unlocked");
        Ok(())
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn phone_mcp_macos_authenticate(
        reason: *const libc::c_char,
        err_buf: *mut libc::c_char,
        err_buf_len: libc::size_t,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn platform_authenticate(reason: &str) -> Result<()> {
    let c_reason = std::ffi::CString::new(reason)
        .unwrap_or_else(|_| std::ffi::CString::new("Authorize Phone MCP /mcp/act").unwrap());
    let mut err_buf = [0u8; 512];
    let rc = unsafe {
        phone_mcp_macos_authenticate(
            c_reason.as_ptr(),
            err_buf.as_mut_ptr().cast::<libc::c_char>(),
            err_buf.len(),
        )
    };
    let err_msg = std::ffi::CStr::from_bytes_until_nul(&err_buf)
        .ok()
        .and_then(|s| s.to_str().ok())
        .unwrap_or("")
        .to_string();

    match rc {
        0 => Ok(()),
        1 => bail!("macOS Touch ID / LocalAuthentication denied: {err_msg}"),
        2 => {
            warn!(error = %err_msg, "LAContext unavailable; attempting osascript GUI confirmation fallback");
            osascript_confirm_fallback(reason, &err_msg)
        }
        other => bail!("unexpected LocalAuthentication status {other}: {err_msg}"),
    }
}

#[cfg(target_os = "macos")]
fn osascript_confirm_fallback(reason: &str, la_err: &str) -> Result<()> {
    let safe_reason = reason.replace('\\', "\\\\").replace('"', "\\\"");
    let script = format!(
        "display dialog \"{safe_reason}\" with title \"Phone MCP /mcp/act\" buttons {{\"Cancel\", \"Authorize\"}} default button \"Authorize\" giving up after 45"
    );
    let out = std::process::Command::new("/usr/bin/osascript")
        .arg("-e")
        .arg(&script)
        .output();
    match out {
        Ok(o) if o.status.success() => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            if stdout.contains("button returned:Authorize") && !stdout.contains("gave up:true") {
                Ok(())
            } else {
                bail!("osascript authorization declined or timed out")
            }
        }
        Ok(o) => bail!(
            "LocalAuthentication unavailable ({la_err}) and osascript fallback failed ({}); run inside a macOS GUI session or pass --no-biometric for automated tests",
            String::from_utf8_lossy(&o.stderr).trim()
        ),
        Err(e) => bail!(
            "LocalAuthentication unavailable ({la_err}) and osascript spawn failed ({e})"
        ),
    }
}

#[cfg(not(target_os = "macos"))]
fn platform_authenticate(_reason: &str) -> Result<()> {
    bail!("biometric session unlock requires macOS LocalAuthentication (pass --no-biometric for headless/non-macOS tests)")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[tokio::test]
    async fn biometric_gate_caches_within_ttl_reprompts_on_expiry_and_fails_closed() {
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_c = calls.clone();
        let gate = BiometricGate::with_verifier(
            true,
            Duration::from_millis(60),
            Arc::new(move |_| {
                calls_c.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
        );

        gate.ensure_unlocked("first").await.unwrap();
        gate.ensure_unlocked("second-cached").await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        tokio::time::sleep(Duration::from_millis(80)).await;
        gate.ensure_unlocked("third-after-expiry").await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Failing verifier must fail closed and never unlock session
        let denied = BiometricGate::with_verifier(
            true,
            Duration::from_secs(600),
            Arc::new(|_| bail!("user cancelled Touch ID")),
        );
        assert!(denied.ensure_unlocked("denied").await.is_err());

        // Disabled gate (--no-biometric) bypasses verifier cleanly
        let bypassed = BiometricGate::with_verifier(
            false,
            Duration::from_secs(600),
            Arc::new(|_| bail!("should never be invoked")),
        );
        bypassed.ensure_unlocked("bypassed").await.unwrap();
    }
}
