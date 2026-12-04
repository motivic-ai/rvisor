//! Rate-limited per-sandbox remote TLS 1.3 `CertificateVerify` signing hook.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_protocol::JobId;

pub const TLS13_SERVER_VERIFY_PREFIX: [u8; 98] = {
    let mut buf = [0x20u8; 98];
    let ctx = b"TLS 1.3, server CertificateVerify\x00";
    let mut i = 0;
    while i < ctx.len() {
        buf[64 + i] = ctx[i];
        i += 1;
    }
    buf
};

/// Exact payload length for SHA-256 TLS 1.3 server `CertificateVerify` (`98 + 32`).
pub const TLS13_VERIFY_PAYLOAD_LEN_SHA256: usize = 130;

/// Exact payload length for SHA-384 TLS 1.3 server `CertificateVerify` (`98 + 48`).
pub const TLS13_VERIFY_PAYLOAD_LEN_SHA384: usize = 146;

/// Opaque per-certificate key handle stored inside [`TlsSignerHook`].
#[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub struct TlsKeyId(pub u64);

/// Supported TLS 1.3 `SignatureScheme` wire identifiers.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
#[repr(u16)]
pub enum TlsSignatureScheme {
    /// `ecdsa_secp256r1_sha256` (`0x0403`).
    EcdsaSecp256r1Sha256 = 0x0403,
    /// `ed25519` (`0x0807`).
    Ed25519 = 0x0807,
}

impl TlsSignatureScheme {
    pub const fn wire_id(self) -> u16 {
        self as u16
    }

    pub const fn from_wire_id(value: u16) -> Option<Self> {
        match value {
            0x0403 => Some(Self::EcdsaSecp256r1Sha256),
            0x0807 => Some(Self::Ed25519),
            _ => None,
        }
    }
}

/// Private key bytes owned exclusively by the worker.
///
/// Redacts all key material from [`fmt::Debug`] and scrubs the underlying
/// buffer on drop without using `unsafe`. Deliberately does not derive
/// `PartialEq`/`Eq` to prevent accidental non-constant-time secret comparisons.
pub struct RedactedKeyMaterial(Vec<u8>);

impl RedactedKeyMaterial {
    /// Wrap raw private key bytes (e.g., PKCS#8 DER).
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }

    /// Expose raw key bytes exclusively to the configured [`TlsSignerBackend`].
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Number of bytes of wrapped key material.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if no key bytes are stored.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl fmt::Debug for RedactedKeyMaterial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RedactedKeyMaterial([REDACTED; {} bytes])", self.0.len())
    }
}

impl Drop for RedactedKeyMaterial {
    fn drop(&mut self) {
        self.0.fill(0);
        let _ = std::hint::black_box(self.0.as_mut_slice());
    }
}

/// Per-sandbox monotonic token-bucket rate limit for remote TLS signing.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TlsSignRateLimit {
    /// Maximum instantaneous signature burst per sandbox.
    pub burst: u32,
    /// Sustained signature refill rate per second per sandbox.
    pub refill_per_sec: u32,
}

impl Default for TlsSignRateLimit {
    fn default() -> Self {
        Self {
            burst: 16,
            refill_per_sec: 8,
        }
    }
}

/// Errors returned by [`TlsSignerHook`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TlsSignError {
    /// Per-sandbox signing token bucket was exhausted.
    RateLimited,
    /// Certificate key id is not registered or belongs to another sandbox.
    UnknownKey,
    /// Requested signature scheme does not match the registered key.
    SchemeMismatch,
    /// Payload failed RFC 8446 §4.4.3 server `CertificateVerify` validation.
    InvalidSigningContext,
    /// Signing backend returned an error.
    Backend(String),
}

impl fmt::Display for TlsSignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited => write!(f, "per-sandbox TLS signing rate limit exceeded"),
            Self::UnknownKey => write!(f, "unknown or unauthorized TLS key id"),
            Self::SchemeMismatch => write!(f, "TLS signature scheme mismatch"),
            Self::InvalidSigningContext => {
                write!(
                    f,
                    "invalid RFC 8446 server CertificateVerify signing context"
                )
            }
            Self::Backend(msg) => write!(f, "TLS signer backend error: {msg}"),
        }
    }
}

impl std::error::Error for TlsSignError {}

/// Validate that `verify_payload` strictly conforms to RFC 8446 §4.4.3 server
/// `CertificateVerify` domain separation so a warden cannot use the worker as
/// an arbitrary signing oracle.
pub fn validate_tls13_server_verify_payload(verify_payload: &[u8]) -> Result<(), TlsSignError> {
    if (verify_payload.len() != TLS13_VERIFY_PAYLOAD_LEN_SHA256
        && verify_payload.len() != TLS13_VERIFY_PAYLOAD_LEN_SHA384)
        || verify_payload[..98] != TLS13_SERVER_VERIFY_PREFIX
    {
        return Err(TlsSignError::InvalidSigningContext);
    }
    Ok(())
}

/// Pluggable cryptographic backend invoked by [`TlsSignerHook`] after
/// authorization, domain-separation validation, and per-sandbox rate limiting.
pub trait TlsSignerBackend: Send + Sync {
    fn sign_with_key(
        &self,
        job_id: JobId,
        key_id: TlsKeyId,
        scheme: TlsSignatureScheme,
        key_material: &[u8],
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, TlsSignError>;
}

/// Default placeholder backend returned when no external TLS signing engine is
/// plugged into the worker process.
#[derive(Copy, Clone, Debug, Default)]
pub struct UnconfiguredTlsSignerBackend;

impl TlsSignerBackend for UnconfiguredTlsSignerBackend {
    fn sign_with_key(
        &self,
        _job_id: JobId,
        _key_id: TlsKeyId,
        _scheme: TlsSignatureScheme,
        _key_material: &[u8],
        _verify_payload: &[u8],
    ) -> Result<Vec<u8>, TlsSignError> {
        Err(TlsSignError::Backend(
            "no TLS signer backend configured".into(),
        ))
    }
}

struct CachedKeyEntry {
    scheme: TlsSignatureScheme,
    material: Arc<RedactedKeyMaterial>,
}

struct TokenBucket {
    /// Scaled fixed-point tokens (`tokens * 1_000` for millisecond precision).
    tokens_milli: u64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(limit: TlsSignRateLimit, now: Instant) -> Self {
        Self {
            tokens_milli: u64::from(limit.burst).saturating_mul(1_000),
            last_refill: now,
        }
    }

    fn try_consume(&mut self, limit: TlsSignRateLimit, now: Instant) -> bool {
        let elapsed_ms = u64::try_from(now.saturating_duration_since(self.last_refill).as_millis())
            .unwrap_or(u64::MAX);
        if elapsed_ms > 0 {
            let cap_milli = u64::from(limit.burst).saturating_mul(1_000);
            let added = elapsed_ms.saturating_mul(u64::from(limit.refill_per_sec));
            self.tokens_milli = self.tokens_milli.saturating_add(added).min(cap_milli);
            self.last_refill = now;
        }
        if self.tokens_milli >= 1_000 {
            self.tokens_milli -= 1_000;
            true
        } else {
            false
        }
    }
}

struct TlsSignerInner {
    keys: HashMap<(JobId, TlsKeyId), CachedKeyEntry>,
    buckets: HashMap<JobId, TokenBucket>,
    revocations: u64,
}

/// Rate-limited per-sandbox remote TLS signing key cache hook owned by
/// `rvisor-worker`.
pub struct TlsSignerHook {
    limit: TlsSignRateLimit,
    backend: Arc<dyn TlsSignerBackend>,
    inner: Mutex<TlsSignerInner>,
}

impl fmt::Debug for TlsSignerHook {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("TlsSignerHook")
            .field("limit", &self.limit)
            .field("registered_keys", &guard.keys.len())
            .field("tracked_buckets", &guard.buckets.len())
            .field("revocations", &guard.revocations)
            .finish()
    }
}

impl Default for TlsSignerHook {
    fn default() -> Self {
        Self::new(
            TlsSignRateLimit::default(),
            Arc::new(UnconfiguredTlsSignerBackend),
        )
    }
}

impl TlsSignerHook {
    /// Create a new signing hook with an explicit rate limit and backend.
    pub fn new(limit: TlsSignRateLimit, backend: Arc<dyn TlsSignerBackend>) -> Self {
        Self {
            limit,
            backend,
            inner: Mutex::new(TlsSignerInner {
                keys: HashMap::new(),
                buckets: HashMap::new(),
                revocations: 0,
            }),
        }
    }

    /// Cache a private key scoped strictly to `job_id` and `key_id`.
    pub fn register_key(
        &self,
        job_id: JobId,
        key_id: TlsKeyId,
        scheme: TlsSignatureScheme,
        key_material: RedactedKeyMaterial,
    ) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.keys.insert(
            (job_id, key_id),
            CachedKeyEntry {
                scheme,
                material: Arc::new(key_material),
            },
        );
    }

    /// Evict and zero all cached private keys and rate-limit state for `job_id`.
    ///
    /// Called automatically when a sandbox exits, fails startup, or is fenced.
    pub fn revoke_job_keys(&self, job_id: JobId) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let before = guard.keys.len();
        guard.keys.retain(|&(jid, _), _| jid != job_id);
        guard.buckets.remove(&job_id);
        let removed = before.saturating_sub(guard.keys.len());
        guard.revocations = guard.revocations.saturating_add(removed as u64);
        removed
    }

    /// Evict and zero all cached keys across the worker (used on self-fence/shutdown).
    pub fn revoke_all(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let removed = guard.keys.len();
        guard.keys.clear();
        guard.buckets.clear();
        guard.revocations = guard.revocations.saturating_add(removed as u64);
        removed
    }

    /// Number of currently cached sandbox signing keys.
    pub fn registered_key_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys
            .len()
    }

    /// Sign a TLS 1.3 `CertificateVerify` payload on behalf of `job_id` at
    /// `Instant::now()`.
    pub fn sign_certificate_verify(
        &self,
        job_id: JobId,
        key_id: TlsKeyId,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, TlsSignError> {
        self.sign_certificate_verify_at(job_id, key_id, scheme, verify_payload, Instant::now())
    }

    /// Sign a TLS 1.3 `CertificateVerify` payload with an explicit monotonic
    /// timestamp (useful for deterministic unit testing of token refill).
    pub fn sign_certificate_verify_at(
        &self,
        job_id: JobId,
        key_id: TlsKeyId,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
        now: Instant,
    ) -> Result<Vec<u8>, TlsSignError> {
        validate_tls13_server_verify_payload(verify_payload)?;

        let material = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard
                .keys
                .get(&(job_id, key_id))
                .ok_or(TlsSignError::UnknownKey)?;
            if entry.scheme != scheme {
                return Err(TlsSignError::SchemeMismatch);
            }
            let mat = Arc::clone(&entry.material);
            let bucket = guard
                .buckets
                .entry(job_id)
                .or_insert_with(|| TokenBucket::new(self.limit, now));
            if !bucket.try_consume(self.limit, now) {
                return Err(TlsSignError::RateLimited);
            }
            mat
        };

        self.backend
            .sign_with_key(job_id, key_id, scheme, material.as_bytes(), verify_payload)
    }
}
