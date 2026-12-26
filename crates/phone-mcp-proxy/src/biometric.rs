use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use tokio::sync::Mutex;
use tracing::{info, warn};

pub type VerifyFn = Arc<dyn Fn(&str) -> Result<()> + Send + Sync>;

/// Outcome of a fresh per-request interactive MCP Elicitation biometric confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElicitationDecision {
    Accept,
    Decline,
    Cancel,
    Timeout,
    Unavailable,
}

pub type ElicitationVerifyFn =
    Arc<dyn Fn(&str) -> Result<ElicitationDecision> + Send + Sync>;

/// RAM-only 10-minute session unlock gate for `/mcp/act` plus uncached per-elicitation
/// native macOS `LocalAuthentication` verifier (Touch ID / Apple Watch / macOS login password).
pub struct BiometricGate {
    enabled: bool,
    ttl: Duration,
    unlocked_until: Mutex<Option<Instant>>,
    /// Serializes concurrent high-risk elicitation Touch ID sheets so macOS prompts never collide.
    elicitation_lock: Mutex<()>,
    verifier: VerifyFn,
    elicitation_verifier: ElicitationVerifyFn,
}

impl BiometricGate {
    pub fn new(enabled: bool, ttl: Duration) -> Self {
        Self::with_verifiers(
            enabled,
            ttl,
            Arc::new(platform_authenticate),
            Arc::new(platform_authenticate_elicitation),
        )
    }

    #[cfg(test)]
    pub fn with_verifier(enabled: bool, ttl: Duration, verifier: VerifyFn) -> Self {
        Self::with_verifiers(
            enabled,
            ttl,
            verifier,
            Arc::new(platform_authenticate_elicitation),
        )
    }

    pub fn with_verifiers(
        enabled: bool,
        ttl: Duration,
        verifier: VerifyFn,
        elicitation_verifier: ElicitationVerifyFn,
    ) -> Self {
        Self {
            enabled,
            ttl,
            unlocked_until: Mutex::new(None),
            elicitation_lock: Mutex::new(()),
            verifier,
            elicitation_verifier,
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

    /// Performs a **brand-new, uncached** local biometric verification for a high-risk MCP
    /// `elicitation/create` prompt.
    ///
    /// Security invariants:
    /// - NEVER reuses or extends the 10-minute `unlocked_until` session cache.
    /// - NEVER bypassed by `--no-biometric` (callers wishing to forward prompts to the MCP host
    ///   must explicitly choose `--elicitation=passthrough`).
    /// - Serialized across concurrent elicitations via `elicitation_lock`.
    /// - Fails closed (`Decline` or `Err`) if Touch ID / policy is unavailable, denied, or timed out.
    pub async fn verify_elicitation(&self, reason: &str) -> Result<ElicitationDecision> {
        let _serial = self.elicitation_lock.lock().await;
        let reason_owned = reason.to_string();
        let verifier = self.elicitation_verifier.clone();
        tokio::task::spawn_blocking(move || verifier(&reason_owned))
            .await
            .map_err(|e| anyhow::anyhow!("elicitation biometric verifier task panicked: {e}"))?
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn phone_mcp_macos_authenticate_with_timeout(
        reason: *const libc::c_char,
        timeout_secs: libc::c_int,
        err_buf: *mut libc::c_char,
        err_buf_len: libc::size_t,
    ) -> libc::c_int;
}

#[cfg(target_os = "macos")]
fn invoke_macos_la(reason: &str, timeout_secs: i32) -> (i32, String) {
    let c_reason = std::ffi::CString::new(reason)
        .unwrap_or_else(|_| std::ffi::CString::new("Authorize Phone MCP /mcp/act").unwrap());
    let mut err_buf = [0u8; 512];
    let rc = unsafe {
        phone_mcp_macos_authenticate_with_timeout(
            c_reason.as_ptr(),
            timeout_secs as libc::c_int,
            err_buf.as_mut_ptr().cast::<libc::c_char>(),
            err_buf.len(),
        )
    };
    let err_msg = std::ffi::CStr::from_bytes_until_nul(&err_buf)
        .ok()
        .and_then(|s| s.to_str().ok())
        .unwrap_or("")
        .to_string();
    (rc, err_msg)
}

#[cfg(target_os = "macos")]
fn platform_authenticate(reason: &str) -> Result<()> {
    let (rc, err_msg) = invoke_macos_la(reason, 60);
    match rc {
        0 => Ok(()),
        1 => bail!("macOS Touch ID / LocalAuthentication denied: {err_msg}"),
        3 => bail!("macOS Touch ID / LocalAuthentication cancelled: {err_msg}"),
        4 => bail!(
            "BIOMETRIC_SESSION_TIMEOUT: macOS Touch ID / password session unlock timed out after 60s (user may not have noticed the Mac prompt)"
        ),
        2 => {
            warn!(error = %err_msg, "LAContext unavailable; attempting osascript GUI confirmation fallback");
            osascript_confirm_fallback(reason, &err_msg)
        }
        other => bail!("unexpected LocalAuthentication status {other}: {err_msg}"),
    }
}

/// Strictly fail-closed per-elicitation macOS `LocalAuthentication` prompt (55s timeout so the
/// signed timeout error reaches the daemon before its 60s `ELICITATION_TIMEOUT`).
/// Never uses `AppKit` and never falls back to `osascript`.
#[cfg(target_os = "macos")]
fn platform_authenticate_elicitation(reason: &str) -> Result<ElicitationDecision> {
    let (rc, err_msg) = invoke_macos_la(reason, 55);
    match rc {
        0 => Ok(ElicitationDecision::Accept),
        1 => {
            warn!(detail = %err_msg, "local biometric elicitation denied or auth failed (failing closed)");
            Ok(ElicitationDecision::Decline)
        }
        2 => {
            warn!(
                detail = %err_msg,
                "macOS LocalAuthentication policy unavailable for elicitation (failing closed)"
            );
            Ok(ElicitationDecision::Unavailable)
        }
        3 => {
            info!(detail = %err_msg, "local biometric elicitation cancelled by user");
            Ok(ElicitationDecision::Cancel)
        }
        4 => {
            warn!(detail = %err_msg, "local biometric elicitation timed out after 55s (failing closed)");
            Ok(ElicitationDecision::Timeout)
        }
        other => {
            warn!(status = other, detail = %err_msg, "unexpected LocalAuthentication status; failing closed");
            Ok(ElicitationDecision::Decline)
        }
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
            } else if stdout.contains("gave up:true") {
                bail!(
                    "BIOMETRIC_SESSION_TIMEOUT: macOS Touch ID / password session unlock timed out after 60s (user may not have noticed the Mac prompt)"
                )
            } else {
                bail!("osascript authorization declined")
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

#[cfg(not(target_os = "macos"))]
fn platform_authenticate_elicitation(_reason: &str) -> Result<ElicitationDecision> {
    warn!("local-biometric elicitation requires macOS LocalAuthentication; failing closed as unavailable");
    Ok(ElicitationDecision::Unavailable)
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

    #[tokio::test]
    async fn elicitation_verifier_never_caches_and_ignores_no_biometric_session_bypass() {
        let session_calls = Arc::new(AtomicUsize::new(0));
        let elicit_calls = Arc::new(AtomicUsize::new(0));
        let sc = session_calls.clone();
        let ec = elicit_calls.clone();

        let gate = BiometricGate::with_verifiers(
            true,
            Duration::from_secs(600),
            Arc::new(move |_| {
                sc.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }),
            Arc::new(move |reason| {
                let n = ec.fetch_add(1, Ordering::SeqCst);
                if reason.contains("cancel") {
                    Ok(ElicitationDecision::Cancel)
                } else if reason.contains("decline") {
                    Ok(ElicitationDecision::Decline)
                } else if reason.contains("timeout") {
                    Ok(ElicitationDecision::Timeout)
                } else if reason.contains("unavailable") {
                    Ok(ElicitationDecision::Unavailable)
                } else {
                    assert!(n < 10);
                    Ok(ElicitationDecision::Accept)
                }
            }),
        );

        // Unlock the 10-minute session first
        gate.ensure_unlocked("session").await.unwrap();
        assert_eq!(session_calls.load(Ordering::SeqCst), 1);

        // Every elicitation call MUST invoke the fresh elicitation verifier (never cached!)
        assert_eq!(
            gate.verify_elicitation("Confirm tap Send").await.unwrap(),
            ElicitationDecision::Accept
        );
        assert_eq!(
            gate.verify_elicitation("Confirm tap Send again").await.unwrap(),
            ElicitationDecision::Accept
        );
        assert_eq!(
            gate.verify_elicitation("please cancel").await.unwrap(),
            ElicitationDecision::Cancel
        );
        assert_eq!(
            gate.verify_elicitation("please decline").await.unwrap(),
            ElicitationDecision::Decline
        );
        assert_eq!(
            gate.verify_elicitation("please timeout").await.unwrap(),
            ElicitationDecision::Timeout
        );
        assert_eq!(
            gate.verify_elicitation("please unavailable").await.unwrap(),
            ElicitationDecision::Unavailable
        );
        assert_eq!(elicit_calls.load(Ordering::SeqCst), 6);
        assert_eq!(session_calls.load(Ordering::SeqCst), 1);

        // Even with --no-biometric (enabled=false), verify_elicitation MUST still run fresh!
        let elicit_calls_2 = Arc::new(AtomicUsize::new(0));
        let ec2 = elicit_calls_2.clone();
        let gate_no_session_bio = BiometricGate::with_verifiers(
            false,
            Duration::from_secs(600),
            Arc::new(|_| bail!("session verifier must not run when disabled")),
            Arc::new(move |_| {
                ec2.fetch_add(1, Ordering::SeqCst);
                Ok(ElicitationDecision::Decline)
            }),
        );
        gate_no_session_bio.ensure_unlocked("bypassed").await.unwrap();
        assert_eq!(
            gate_no_session_bio
                .verify_elicitation("high-risk delete")
                .await
                .unwrap(),
            ElicitationDecision::Decline
        );
        assert_eq!(elicit_calls_2.load(Ordering::SeqCst), 1);
    }
}
