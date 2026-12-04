use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::io;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::TenantId;

use super::codec::{base64_decode, base64_encode, json};
use super::config::ApiClientConfig;
use super::http::HttpApiClient;
use super::parsers::{normalize_cache_key, parse_error_envelope, required_str};

// ===========================================================================
// 5. Dedicated-Pool Async Remote Signer (RFC 8446 §4.4.3 + Hazard B:F4.3)
// ===========================================================================

/// 64 space bytes (`0x20`) leading every TLS 1.3 `CertificateVerify` signing input (RFC 8446 §4.4.3).
pub const TLS13_CERT_VERIFY_SPACES: [u8; 64] = [0x20; 64];

/// Context string + NUL separator for TLS 1.3 server `CertificateVerify` (34 bytes).
pub const TLS13_SERVER_CERT_VERIFY_CONTEXT: &[u8; 34] = b"TLS 1.3, server CertificateVerify\0";

/// Total RFC 8446 §4.4.3 fixed prefix length (`64 + 34 = 98` bytes).
pub const TLS13_SERVER_CERT_VERIFY_PREFIX_LEN: usize = 98;

/// Expected total signing input length for SHA-256 transcript hashes (`98 + 32 = 130` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA256_LEN: usize = 130;

/// Expected total signing input length for SHA-384 transcript hashes (`98 + 48 = 146` bytes).
pub const TLS13_SERVER_CERT_VERIFY_SHA384_LEN: usize = 146;

/// Supported remote TLS 1.3 `CertificateVerify` signature schemes.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum RemoteSignScheme {
    EcdsaP256Sha256,
    EcdsaP384Sha384,
    Ed25519,
}

impl RemoteSignScheme {
    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::EcdsaP256Sha256 => "ecdsa_p256_sha256",
            Self::EcdsaP384Sha384 => "ecdsa_p384_sha384",
            Self::Ed25519 => "ed25519",
        }
    }
}

/// Request submitted to [`AsyncRemoteSignerPool::submit`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SignRequest {
    pub hostname: String,
    pub tenant_id: TenantId,
    pub cert_id: u64,
    pub scheme: RemoteSignScheme,
    /// Full RFC 8446 §4.4.3 signing input: 98-byte server context prefix + 32/48-byte transcript hash.
    pub payload: Vec<u8>,
}

/// Errors returned by [`AsyncRemoteSignerPool`], [`SignTicket`], and [`RemoteSignBackend`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SignPoolError {
    /// Payload violated RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix or length rules.
    InvalidTls13ContextPrefix { reason: String },
    /// Per-tenant token-bucket rate limit exceeded (Hazard B:F4.3).
    RateLimited { tenant_id: TenantId },
    /// Dedicated signer work queue is full (bounded backpressure).
    QueueFull { max_queue_depth: usize },
    /// Signer pool has been shut down.
    PoolShutdown,
    /// Caller's `recv_timeout` elapsed before signature completed.
    Timeout,
    /// Remote signing backend returned an error or invalid response.
    BackendFailed(String),
}

impl fmt::Display for SignPoolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidTls13ContextPrefix { reason } => {
                write!(
                    f,
                    "invalid RFC 8446 server CertificateVerify payload: {reason}"
                )
            }
            Self::RateLimited { tenant_id } => {
                write!(
                    f,
                    "remote signer rate limit exceeded for tenant {tenant_id}"
                )
            }
            Self::QueueFull { max_queue_depth } => {
                write!(
                    f,
                    "remote signer queue full (max_queue_depth={max_queue_depth})"
                )
            }
            Self::PoolShutdown => write!(f, "remote signer pool shut down"),
            Self::Timeout => write!(f, "remote signer ticket timed out"),
            Self::BackendFailed(msg) => write!(f, "remote signer backend failed: {msg}"),
        }
    }
}

impl std::error::Error for SignPoolError {}

/// Strictly validate that `payload` is a compliant RFC 8446 §4.4.3 TLS 1.3 server
/// `CertificateVerify` signing input:
/// - Total length MUST be `130` (SHA-256 transcript hash) or `146` (SHA-384 transcript hash),
/// - Bytes `0..64` MUST all be `0x20`,
/// - Bytes `64..98` MUST equal `b"TLS 1.3, server CertificateVerify\0"`.
pub fn validate_tls13_server_cert_verify_payload(payload: &[u8]) -> Result<(), SignPoolError> {
    if payload.len() != TLS13_SERVER_CERT_VERIFY_SHA256_LEN
        && payload.len() != TLS13_SERVER_CERT_VERIFY_SHA384_LEN
    {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: format!(
                "expected length 130 (SHA-256) or 146 (SHA-384), got {}",
                payload.len()
            ),
        });
    }
    if payload[..64] != TLS13_CERT_VERIFY_SPACES
        || &payload[64..TLS13_SERVER_CERT_VERIFY_PREFIX_LEN] != TLS13_SERVER_CERT_VERIFY_CONTEXT
    {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: "missing RFC 8446 §4.4.3 98-byte server CertificateVerify context prefix"
                .to_owned(),
        });
    }
    Ok(())
}

/// Construct a compliant RFC 8446 §4.4.3 TLS 1.3 server `CertificateVerify` signing payload
/// from a 32-byte (SHA-256) or 48-byte (SHA-384) handshake transcript hash.
pub fn build_tls13_server_cert_verify_payload(
    transcript_hash: &[u8],
) -> Result<Vec<u8>, SignPoolError> {
    if transcript_hash.len() != 32 && transcript_hash.len() != 48 {
        return Err(SignPoolError::InvalidTls13ContextPrefix {
            reason: format!(
                "transcript hash must be 32 or 48 bytes, got {}",
                transcript_hash.len()
            ),
        });
    }
    let mut out = Vec::with_capacity(TLS13_SERVER_CERT_VERIFY_PREFIX_LEN + transcript_hash.len());
    out.extend_from_slice(&TLS13_CERT_VERIFY_SPACES);
    out.extend_from_slice(TLS13_SERVER_CERT_VERIFY_CONTEXT);
    out.extend_from_slice(transcript_hash);
    Ok(out)
}

/// Pluggable remote signing backend invoked on [`AsyncRemoteSignerPool`] worker threads.
pub trait RemoteSignBackend: Send + Sync {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError>;
}

/// HTTP/1.1 [`RemoteSignBackend`] calling `POST /v1/internal/ingress/sign`.
pub struct HttpRemoteSignBackend {
    config: ApiClientConfig,
    client: HttpApiClient,
}

impl HttpRemoteSignBackend {
    pub fn new(config: ApiClientConfig) -> Self {
        let client = HttpApiClient::new(config.clone());
        Self { config, client }
    }
}

impl RemoteSignBackend for HttpRemoteSignBackend {
    fn sign(&self, request: &SignRequest) -> Result<Vec<u8>, SignPoolError> {
        // Defense-in-depth: never transmit a non-RFC-8446 signing payload over the wire.
        validate_tls13_server_cert_verify_payload(&request.payload)?;

        let normalized_host = normalize_cache_key(&request.hostname)
            .ok_or_else(|| SignPoolError::BackendFailed("empty hostname in SignRequest".into()))?;
        let mut obj = BTreeMap::new();
        obj.insert(
            "hostname".to_owned(),
            json::JsonValue::String(normalized_host),
        );
        obj.insert(
            "tenant_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(request.tenant_id)),
        );
        obj.insert(
            "cert_id".to_owned(),
            json::JsonValue::Number(json::JsonNumber::Uint(request.cert_id)),
        );
        obj.insert(
            "scheme".to_owned(),
            json::JsonValue::String(request.scheme.as_wire_str().to_owned()),
        );
        obj.insert(
            "payload_b64".to_owned(),
            json::JsonValue::String(base64_encode(&request.payload)),
        );
        let body = json::JsonValue::Object(obj).to_json_string();
        let token = self
            .config
            .signer_token
            .as_deref()
            .or(self.config.bearer_token.as_deref());

        let resp = self
            .client
            .request(
                "POST",
                "/v1/internal/ingress/sign",
                Some(body.as_bytes()),
                token,
                self.config.io_timeout,
            )
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;

        if resp.status != 200 {
            let (code, _) = parse_error_envelope(&resp.body)
                .map_err(|e| SignPoolError::BackendFailed(format!("HTTP {} ({e})", resp.status)))?;
            return Err(SignPoolError::BackendFailed(format!(
                "HTTP {} ({code})",
                resp.status
            )));
        }

        let val = json::parse_bytes(&resp.body)
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;
        let map = val.as_object().ok_or_else(|| {
            SignPoolError::BackendFailed("sign response is not a JSON object".into())
        })?;
        let sig_b64 = required_str(map, "signature_b64")
            .map_err(|e| SignPoolError::BackendFailed(e.to_string()))?;
        let sig = base64_decode(sig_b64)
            .map_err(|e| SignPoolError::BackendFailed(format!("invalid signature_b64: {e}")))?;
        if sig.is_empty() {
            return Err(SignPoolError::BackendFailed(
                "signer returned empty signature".into(),
            ));
        }
        Ok(sig)
    }
}

/// Configuration for [`AsyncRemoteSignerPool`].
#[derive(Clone, Debug)]
pub struct AsyncRemoteSignerConfig {
    /// Dedicated worker thread count (clamped `>= 1`; default: 4).
    pub worker_threads: usize,
    /// Bounded pending queue capacity (clamped `>= 1`; default: 256).
    pub max_queue_depth: usize,
    /// Per-tenant sustained signing rate in requests/sec (`0.0` disables rate limiting; default: 100.0).
    pub per_tenant_rate_per_sec: f64,
    /// Per-tenant burst tokens allowed when `per_tenant_rate_per_sec > 0.0` (clamped `>= 1`; default: 20).
    pub per_tenant_burst: u32,
}

impl Default for AsyncRemoteSignerConfig {
    fn default() -> Self {
        Self {
            worker_threads: 4,
            max_queue_depth: 256,
            per_tenant_rate_per_sec: 100.0,
            per_tenant_burst: 20,
        }
    }
}

/// Snapshot of [`AsyncRemoteSignerPool`] operational counters.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct SignPoolStats {
    pub submitted: u64,
    pub completed: u64,
    pub failed: u64,
    pub rejected_prefix: u64,
    pub rejected_rate_limited: u64,
    pub rejected_queue_full: u64,
    pub in_flight: usize,
    pub queued: usize,
}

struct TicketInner {
    state: Mutex<Option<Result<Vec<u8>, SignPoolError>>>,
    cv: Condvar,
}

impl TicketInner {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            cv: Condvar::new(),
        }
    }

    fn complete(&self, res: Result<Vec<u8>, SignPoolError>) {
        let mut guard = self.state.lock().unwrap();
        if guard.is_none() {
            *guard = Some(res);
            self.cv.notify_all();
        }
    }
}

/// Non-blocking completion handle returned immediately by [`AsyncRemoteSignerPool::submit`].
pub struct SignTicket {
    inner: Arc<TicketInner>,
}

impl SignTicket {
    /// Return `true` if the signing operation has finished (successfully or with an error).
    pub fn is_ready(&self) -> bool {
        self.inner.state.lock().unwrap().is_some()
    }

    /// Non-blocking poll for completion.
    ///
    /// Returns `None` while the signing request is still queued or running on a worker thread,
    /// and `Some(result)` once completed (consuming the result).
    pub fn try_recv(&self) -> Option<Result<Vec<u8>, SignPoolError>> {
        self.inner.state.lock().unwrap().take()
    }

    /// Wait up to `timeout` for completion without busy-spinning.
    ///
    /// Returns [`SignPoolError::Timeout`] if still pending when `timeout` expires (the ticket
    /// remains valid and can be polled again).
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, SignPoolError> {
        let deadline = Instant::now() + timeout;
        let mut guard = self.inner.state.lock().unwrap();
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(SignPoolError::Timeout);
            }
            let wait_for = deadline.saturating_duration_since(now);
            let (next, _) = self.inner.cv.wait_timeout(guard, wait_for).unwrap();
            guard = next;
        }
    }

    /// Block until the signing operation completes or the pool shuts down.
    pub fn recv(&self) -> Result<Vec<u8>, SignPoolError> {
        let mut guard = self.inner.state.lock().unwrap();
        loop {
            if let Some(res) = guard.take() {
                return res;
            }
            guard = self.inner.cv.wait(guard).unwrap();
        }
    }
}

struct TenantBucket {
    tokens: f64,
    last_refill: Instant,
}

struct SignJob {
    request: SignRequest,
    ticket: Arc<TicketInner>,
}

struct PoolSharedState {
    queue: VecDeque<SignJob>,
    buckets: HashMap<TenantId, TenantBucket>,
    shutdown: bool,
    stats: SignPoolStats,
}

struct PoolCore {
    max_queue_depth: usize,
    per_tenant_rate_per_sec: f64,
    per_tenant_burst: f64,
    state: Mutex<PoolSharedState>,
    cv: Condvar,
}

/// Dedicated bounded worker-thread remote signing pool that keeps proxy reactor threads
/// strictly non-blocking during TLS 1.3 `CertificateVerify` remote signing RPCs.
pub struct AsyncRemoteSignerPool {
    core: Arc<PoolCore>,
    workers: Vec<JoinHandle<()>>,
}

impl AsyncRemoteSignerPool {
    /// Start an [`AsyncRemoteSignerPool`] backed by `backend`.
    pub fn start(
        config: AsyncRemoteSignerConfig,
        backend: Arc<dyn RemoteSignBackend>,
    ) -> io::Result<Self> {
        let worker_count = config.worker_threads.max(1);
        let max_queue_depth = config.max_queue_depth.max(1);
        let rate =
            if config.per_tenant_rate_per_sec.is_finite() && config.per_tenant_rate_per_sec > 0.0 {
                config.per_tenant_rate_per_sec
            } else {
                0.0
            };
        let burst = f64::from(config.per_tenant_burst.max(1));

        let core = Arc::new(PoolCore {
            max_queue_depth,
            per_tenant_rate_per_sec: rate,
            per_tenant_burst: burst,
            state: Mutex::new(PoolSharedState {
                queue: VecDeque::with_capacity(max_queue_depth.min(1024)),
                buckets: HashMap::new(),
                shutdown: false,
                stats: SignPoolStats::default(),
            }),
            cv: Condvar::new(),
        });

        let mut workers = Vec::with_capacity(worker_count);
        for idx in 0..worker_count {
            let core_bg = Arc::clone(&core);
            let backend_bg = Arc::clone(&backend);
            match thread::Builder::new()
                .name(format!("rvisor-remote-signer-{idx}"))
                .spawn(move || signer_worker_loop(&core_bg, backend_bg.as_ref()))
            {
                Ok(h) => workers.push(h),
                Err(e) => {
                    // Clean up already-spawned workers before returning error.
                    {
                        let mut st = core.state.lock().unwrap();
                        st.shutdown = true;
                        core.cv.notify_all();
                    }
                    for h in workers {
                        let _ = h.join();
                    }
                    return Err(e);
                }
            }
        }

        Ok(Self { core, workers })
    }

    /// Non-blocking submission of a TLS 1.3 `CertificateVerify` signing request.
    ///
    /// Enforces in order:
    /// 1. Strict RFC 8446 §4.4.3 98-byte server `CertificateVerify` prefix + length (`130` or `146`).
    /// 2. Per-tenant token-bucket rate limit (Hazard B:F4.3).
    /// 3. Bounded queue depth (`max_queue_depth`).
    pub fn submit(&self, request: SignRequest) -> Result<SignTicket, SignPoolError> {
        if let Err(err) = validate_tls13_server_cert_verify_payload(&request.payload) {
            self.core.state.lock().unwrap().stats.rejected_prefix += 1;
            return Err(err);
        }

        let now = Instant::now();
        let mut st = self.core.state.lock().unwrap();
        if st.shutdown {
            return Err(SignPoolError::PoolShutdown);
        }

        // 1. Check per-tenant token bucket without consuming a token yet so QueueFull never
        //    burns a tenant's rate-limit budget.
        if self.core.per_tenant_rate_per_sec > 0.0 {
            let bucket = st
                .buckets
                .entry(request.tenant_id)
                .or_insert_with(|| TenantBucket {
                    tokens: self.core.per_tenant_burst,
                    last_refill: now,
                });
            let elapsed = now
                .saturating_duration_since(bucket.last_refill)
                .as_secs_f64();
            bucket.tokens = (bucket.tokens + elapsed * self.core.per_tenant_rate_per_sec)
                .min(self.core.per_tenant_burst);
            bucket.last_refill = now;
            if bucket.tokens < 1.0 {
                st.stats.rejected_rate_limited += 1;
                return Err(SignPoolError::RateLimited {
                    tenant_id: request.tenant_id,
                });
            }
        }

        // 2. Enforce bounded queue depth.
        if st.queue.len() >= self.core.max_queue_depth {
            st.stats.rejected_queue_full += 1;
            return Err(SignPoolError::QueueFull {
                max_queue_depth: self.core.max_queue_depth,
            });
        }

        // 3. Deduct token and enqueue job.
        if self.core.per_tenant_rate_per_sec > 0.0
            && let Some(bucket) = st.buckets.get_mut(&request.tenant_id)
        {
            bucket.tokens = (bucket.tokens - 1.0).max(0.0);
        }

        let ticket_inner = Arc::new(TicketInner::new());
        st.queue.push_back(SignJob {
            request,
            ticket: Arc::clone(&ticket_inner),
        });
        st.stats.submitted += 1;
        st.stats.queued = st.queue.len();
        self.core.cv.notify_one();

        Ok(SignTicket {
            inner: ticket_inner,
        })
    }

    /// Snapshot current pool statistics.
    pub fn stats(&self) -> SignPoolStats {
        self.core.state.lock().unwrap().stats
    }

    /// Gracefully shut down the worker pool, failing any unstarted queued tickets with
    /// [`SignPoolError::PoolShutdown`] and joining every worker thread.
    pub fn shutdown(&mut self) {
        let abandoned: Vec<SignJob> = {
            let mut st = self.core.state.lock().unwrap();
            st.shutdown = true;
            let drained: Vec<SignJob> = st.queue.drain(..).collect();
            st.stats.queued = 0;
            self.core.cv.notify_all();
            drained
        };
        for job in abandoned {
            job.ticket.complete(Err(SignPoolError::PoolShutdown));
        }
        for h in self.workers.drain(..) {
            let _ = h.join();
        }
    }
}

impl Drop for AsyncRemoteSignerPool {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn signer_worker_loop(core: &PoolCore, backend: &dyn RemoteSignBackend) {
    loop {
        let job = {
            let mut st = core.state.lock().unwrap();
            loop {
                if let Some(job) = st.queue.pop_front() {
                    st.stats.queued = st.queue.len();
                    st.stats.in_flight += 1;
                    break job;
                }
                if st.shutdown {
                    return;
                }
                st = core.cv.wait(st).unwrap();
            }
        };

        let result = backend.sign(&job.request);
        {
            let mut st = core.state.lock().unwrap();
            st.stats.in_flight = st.stats.in_flight.saturating_sub(1);
            match &result {
                Ok(_) => st.stats.completed += 1,
                Err(_) => st.stats.failed += 1,
            }
        }
        job.ticket.complete(result);
    }
}
