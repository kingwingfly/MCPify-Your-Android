use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;

use axum::body::Body;
use axum::response::Response;
use http::{Request, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use phone_mcp_core::pqc::{
    ACT_MAX_BODY_BYTES, ACT_MAX_CLOCK_SKEW_SECS, HEADER_ACT_NONCE, HEADER_ACT_SIG, HEADER_ACT_TS,
    build_act_transcript, sha384, validate_act_nonce, verify_act_request,
};
use phone_mcp_core::types::TlsSessionAuth;

const NONCE_TTL: Duration = Duration::from_secs(60);
const MAX_NONCES_PER_CERT: usize = 4_096;
const DEFAULT_RATE_PER_MIN: f64 = 30.0;
const DEFAULT_BURST: f64 = 10.0;

#[derive(Debug)]
struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

#[derive(Debug, Default)]
struct NonceCache {
    seen: HashMap<String, Instant>,
    order: VecDeque<(String, Instant)>,
}

impl NonceCache {
    fn prune(&mut self, now: Instant) {
        while let Some((_nonce, exp)) = self.order.front() {
            if *exp <= now || self.seen.len() > MAX_NONCES_PER_CERT {
                let (n, e) = self.order.pop_front().unwrap();
                if self.seen.get(&n) == Some(&e) {
                    self.seen.remove(&n);
                }
            } else {
                break;
            }
        }
    }

    fn contains(&mut self, nonce: &str, now: Instant) -> bool {
        self.prune(now);
        self.seen.get(nonce).is_some_and(|&exp| exp > now)
    }

    fn insert(&mut self, nonce: String, now: Instant) -> bool {
        self.prune(now);
        if self.seen.get(&nonce).is_some_and(|&exp| exp > now) {
            return false;
        }
        let exp = now + NONCE_TTL;
        self.seen.insert(nonce.clone(), exp);
        self.order.push_back((nonce, exp));
        true
    }
}

#[derive(Clone)]
pub struct ActAuthGuard {
    rate_per_sec: f64,
    burst: f64,
    buckets: Arc<Mutex<HashMap<[u8; 48], TokenBucket>>>,
    nonces: Arc<Mutex<HashMap<[u8; 48], NonceCache>>>,
}

/// Bound to the authenticated request in the HTTP extensions. The outer
/// request already cost one token, even for an invalid or rejected batch.
#[derive(Clone)]
pub(crate) struct ActBudget {
    guard: ActAuthGuard,
    cert: [u8; 48],
}

impl ActBudget {
    pub fn reserve_batch(&self, steps: usize) -> bool {
        steps == 1 || (steps > 1 && self.guard.charge(self.cert, steps - 1))
    }
}

impl Default for ActAuthGuard {
    fn default() -> Self {
        Self::new(DEFAULT_RATE_PER_MIN, DEFAULT_BURST)
    }
}

impl ActAuthGuard {
    pub fn new(rate_per_min: f64, burst: f64) -> Self {
        Self {
            rate_per_sec: rate_per_min / 60.0,
            burst,
            buckets: Arc::new(Mutex::new(HashMap::new())),
            nonces: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn charge(&self, cert_fp: [u8; 48], cost: usize) -> bool {
        let mut map = self.buckets.lock();
        let now = Instant::now();
        let b = map.entry(cert_fp).or_insert_with(|| TokenBucket {
            tokens: self.burst,
            last_refill: now,
        });
        let elapsed = now.duration_since(b.last_refill).as_secs_f64();
        b.tokens = (b.tokens + elapsed * self.rate_per_sec).min(self.burst);
        b.last_refill = now;
        if b.tokens >= cost as f64 {
            b.tokens -= cost as f64;
            true
        } else {
            false
        }
    }

    fn is_nonce_replayed(&self, cert_fp: [u8; 48], nonce: &str) -> bool {
        let mut map = self.nonces.lock();
        let now = Instant::now();
        map.get_mut(&cert_fp)
            .is_some_and(|cache| cache.contains(nonce, now))
    }

    fn record_nonce(&self, cert_fp: [u8; 48], nonce: String) -> bool {
        let mut map = self.nonces.lock();
        let now = Instant::now();
        map.entry(cert_fp).or_default().insert(nonce, now)
    }

    /// Authenticate and verify an incoming `/mcp/act` HTTP request BEFORE Axum prefix-stripping.
    /// Buffers ONLY the request body (capped at 256 KiB); responses stream through untouched.
    pub async fn authenticate_request(
        &self,
        req: Request<Incoming>,
        auth: &TlsSessionAuth,
    ) -> Result<Request<Body>, Response> {
        self.authenticate_inner(req, auth, true).await
    }

    /// Authenticate and verify an emergency control request (e.g. `POST /internal/vd/pause`).
    /// Enforces the exact same `client-act` role, channel-bound ML-DSA-87 detached signature,
    /// +-30s clock skew, anti-replay nonce LRU, and 256 KiB cap, while bypassing the `/mcp/act`
    /// rate-limit bucket so emergency stop is never throttled by a busy agent.
    pub async fn authenticate_emergency_request(
        &self,
        req: Request<Incoming>,
        auth: &TlsSessionAuth,
    ) -> Result<Request<Body>, Response> {
        self.authenticate_inner(req, auth, false).await
    }

    async fn authenticate_inner(
        &self,
        req: Request<Incoming>,
        auth: &TlsSessionAuth,
        enforce_rate_limit: bool,
    ) -> Result<Request<Body>, Response> {
        // 1. Strict role isolation: client-readonly MUST receive 403 Forbidden
        if !auth.role.allows_act() {
            return Err(error_response(
                StatusCode::FORBIDDEN,
                "client certificate role does not permit /mcp/act",
            ));
        }

        // 2. Per-cert token-bucket rate limiter
        if enforce_rate_limit && !self.charge(auth.cert_sha384, 1) {
            return Err(error_response(
                StatusCode::TOO_MANY_REQUESTS,
                "rate limit exceeded for /mcp/act",
            ));
        }

        // 3. Fast-path Content-Length cap check
        if let Some(cl) = req
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<usize>().ok())
            && cl > ACT_MAX_BODY_BYTES
        {
            return Err(error_response(
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body exceeds 256 KiB limit",
            ));
        }

        // 4. Parse and validate detached ML-DSA-87 auth headers
        let ts_raw = req
            .headers()
            .get(HEADER_ACT_TS)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .ok_or_else(|| error_response(StatusCode::UNAUTHORIZED, "missing X-Phone-Mcp-Ts"))?;
        let ts: i64 = ts_raw
            .parse()
            .map_err(|_| error_response(StatusCode::UNAUTHORIZED, "invalid X-Phone-Mcp-Ts"))?;

        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        if (now_secs - ts).abs() > ACT_MAX_CLOCK_SKEW_SECS {
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "X-Phone-Mcp-Ts outside +-30s window",
            ));
        }

        let nonce = req
            .headers()
            .get(HEADER_ACT_NONCE)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .ok_or_else(|| error_response(StatusCode::UNAUTHORIZED, "missing X-Phone-Mcp-Nonce"))?
            .to_string();
        if validate_act_nonce(&nonce).is_err() {
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "invalid X-Phone-Mcp-Nonce format",
            ));
        }

        let sig_b64 = req
            .headers()
            .get(HEADER_ACT_SIG)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| error_response(StatusCode::UNAUTHORIZED, "missing X-Phone-Mcp-Sig"))?
            .to_string();

        let mcp_session_id = req
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        if self.is_nonce_replayed(auth.cert_sha384, &nonce) {
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "replayed X-Phone-Mcp-Nonce",
            ));
        }

        // 5. Buffer ONLY request body under hard 256 KiB cap
        let (mut parts, body) = req.into_parts();
        let body_bytes = Limited::new(body, ACT_MAX_BODY_BYTES)
            .collect()
            .await
            .map_err(|_| {
                error_response(
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body exceeded 256 KiB cap or read error",
                )
            })?
            .to_bytes();

        let method = parts.method.as_str();
        let path = parts.uri.path();
        let query = parts.uri.query().unwrap_or("");
        let body_hash = sha384(&body_bytes);

        let transcript = build_act_transcript(
            method,
            path,
            query,
            &mcp_session_id,
            ts,
            &nonce,
            &auth.exporter_key,
            &body_hash,
        );

        // 6. Verify detached ML-DSA-87 signature against live mTLS leaf cert & TLS exporter key
        if let Err(e) = verify_act_request(&auth.client_cert_der, &transcript, &sig_b64) {
            tracing::warn!(
                client = %auth.client_label,
                error = %e,
                "rejected /mcp/act detached ML-DSA-87 signature"
            );
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "invalid ML-DSA-87 channel-bound signature",
            ));
        }

        // 7. Atomically commit nonce after cryptographic verification
        if !self.record_nonce(auth.cert_sha384, nonce) {
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "concurrent replayed X-Phone-Mcp-Nonce",
            ));
        }

        if enforce_rate_limit {
            parts.extensions.insert(ActBudget {
                guard: self.clone(),
                cert: auth.cert_sha384,
            });
        }
        parts.extensions.insert(auth.clone());
        Ok(Request::from_parts(parts, Body::from(body_bytes)))
    }
}

fn error_response(status: StatusCode, msg: &str) -> Response {
    let body = serde_json::json!({
        "error": msg,
        "status": status.as_u16(),
    })
    .to_string();
    Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(body))
        .unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_and_nonce_cache_enforce_limits() {
        let guard = ActAuthGuard::new(60.0, 2.0);
        let fp = [0x11u8; 48];
        assert!(guard.charge(fp, 1));
        assert!(guard.charge(fp, 1));
        assert!(!guard.charge(fp, 1));

        assert!(!guard.is_nonce_replayed(fp, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(guard.record_nonce(fp, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()));
        assert!(guard.is_nonce_replayed(fp, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(!guard.record_nonce(fp, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()));
    }

    #[test]
    fn batch_reserves_all_extra_tokens_once_per_certificate() {
        let guard = ActAuthGuard::new(0.0, 5.0);
        let cert = [0x12; 48];
        let budget = ActBudget {
            guard: guard.clone(),
            cert,
        };
        assert!(guard.charge(cert, 1));
        assert!(!budget.reserve_batch(0));
        assert!(!budget.reserve_batch(6));
        assert!(budget.reserve_batch(1));
        assert!(budget.reserve_batch(5));
        assert!(!guard.charge(cert, 1));
        assert!(guard.charge([0x13; 48], 5));
    }
}
