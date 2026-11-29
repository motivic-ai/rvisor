#![forbid(unsafe_code)]

//! Cross-swath worker hooks:
//!
//! - [`TlsSignerHook`]: rate-limited per-sandbox remote TLS 1.3
//!   `CertificateVerify` key-cache seam with RFC 8446 §4.4.3 domain-separation
//!   validation, monotonic token-bucket rate limiting, private-key redaction in
//!   [`fmt::Debug`], and zeroing on revocation/drop. Designed to integrate
//!   cleanly with `rvisor-kernel-net::tls::WorkerRemoteSigner`.
//! - [`GpuCleanupHook`]: GPU slot scrub & `rvisor-warden-gpuio` broker cleanup
//!   seam invoked automatically on sandbox exit, startup failure, worker drain,
//!   and self-fencing.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use rvisor_protocol::JobId;

/// RFC 8446 §4.4.3 server `CertificateVerify` prefix: 64 ASCII spaces + context
/// string `"TLS 1.3, server CertificateVerify\0"`.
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

/// Why a GPU cleanup/scrub transition was triggered by `rvisor-worker`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum GpuCleanupReason {
    SandboxExited,
    SandboxKilled,
    StartupFailed,
    WorkerDrain,
    SelfFenced,
}

/// Lifecycle state tracked for one GPU device minor by [`DefaultGpuCleanupAdapter`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GpuSlotState {
    Dirty { reason: GpuCleanupReason },
    Scrubbing,
    Clean,
    Assigned(JobId),
    Faulted(String),
}

/// Summary of cleanup actions taken for a single sandbox.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct GpuCleanupReport {
    pub job_id: JobId,
    pub slots_marked_dirty: usize,
    pub brokers_detached: usize,
}

/// Adapter trait decoupling `rvisor-worker` lifecycle events from concrete GPU
/// scrub managers and `rvisor-warden-gpuio` broker teardown.
pub trait GpuScrubAdapter: fmt::Debug + Send + Sync {
    /// Record assignment of GPU device minors to `job_id`.
    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String>;

    /// Register an optional `rvisor-warden-gpuio` broker Unix socket for `job_id`.
    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf);

    /// Mark assigned GPU slots dirty and clean up broker state on sandbox exit/failure/fence.
    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport;

    /// Notify adapter that the worker entered drain/cordon; returns count of dirty slots.
    fn on_worker_drain(&self) -> usize;
}

struct DefaultGpuCleanupState {
    slots: BTreeMap<u32, GpuSlotState>,
    job_brokers: HashMap<JobId, PathBuf>,
    cleanups_completed: u64,
    drains_notified: u64,
}

/// Default in-process GPU scrub & `rvisor-warden-gpuio` broker cleanup adapter.
///
/// Tracks per-minor GPU slot state (`Dirty -> Scrubbing -> Clean -> Assigned ->
/// Dirty`) so freed GPUs are never reassigned before scrubbing, and records
/// `rvisor-warden-gpuio` broker socket detach/cleanup on sandbox exit or drain.
pub struct DefaultGpuCleanupAdapter {
    inner: Mutex<DefaultGpuCleanupState>,
}

impl fmt::Debug for DefaultGpuCleanupAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("DefaultGpuCleanupAdapter")
            .field("slots", &guard.slots)
            .field("tracked_brokers", &guard.job_brokers.len())
            .field("cleanups_completed", &guard.cleanups_completed)
            .field("drains_notified", &guard.drains_notified)
            .finish()
    }
}

impl Default for DefaultGpuCleanupAdapter {
    fn default() -> Self {
        Self::new(0)
    }
}

impl DefaultGpuCleanupAdapter {
    /// Initialize an adapter managing `gpu_count` host GPU minors (`0..gpu_count`).
    ///
    /// Newly discovered slots start in [`GpuSlotState::Clean`] when explicitly
    /// marked or [`GpuSlotState::Dirty`] until scrubbed; use
    /// [`Self::with_dirty_inventory`] to require boot-time scrubbing before
    /// first assignment.
    pub fn new(gpu_count: u16) -> Self {
        let mut slots = BTreeMap::new();
        for minor in 0..u32::from(gpu_count) {
            slots.insert(minor, GpuSlotState::Clean);
        }
        Self {
            inner: Mutex::new(DefaultGpuCleanupState {
                slots,
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
        }
    }

    /// Initialize an adapter where every slot starts [`GpuSlotState::Dirty`]
    /// until explicitly scrubbed.
    pub fn with_dirty_inventory(gpu_count: u16) -> Self {
        let mut slots = BTreeMap::new();
        for minor in 0..u32::from(gpu_count) {
            slots.insert(
                minor,
                GpuSlotState::Dirty {
                    reason: GpuCleanupReason::WorkerDrain,
                },
            );
        }
        Self {
            inner: Mutex::new(DefaultGpuCleanupState {
                slots,
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
        }
    }

    /// Inspect current state of GPU minor `minor`.
    pub fn slot_state(&self, minor: u32) -> Option<GpuSlotState> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .get(&minor)
            .cloned()
    }

    /// List all device minors currently requiring scrub before reassignment.
    pub fn dirty_slots(&self) -> Vec<u32> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .iter()
            .filter_map(|(&minor, st)| matches!(st, GpuSlotState::Dirty { .. }).then_some(minor))
            .collect()
    }

    /// Transition a `Dirty` slot through `Scrubbing` to `Clean`.
    pub fn complete_scrub(&self, minor: u32) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = guard.slots.get_mut(&minor) else {
            return Err(format!("unknown GPU minor {minor}"));
        };
        match slot {
            GpuSlotState::Dirty { .. } | GpuSlotState::Scrubbing => {
                *slot = GpuSlotState::Clean;
                Ok(())
            }
            other => Err(format!("cannot scrub GPU minor {minor} in state {other:?}")),
        }
    }

    /// Number of sandbox cleanup callbacks executed.
    pub fn cleanups_completed(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cleanups_completed
    }

    /// Number of worker drain notifications received.
    pub fn drains_notified(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drains_notified
    }
}

impl GpuScrubAdapter for DefaultGpuCleanupAdapter {
    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &minor in device_minors {
            match guard.slots.get(&minor) {
                Some(GpuSlotState::Clean) => {}
                Some(other) => {
                    return Err(format!(
                        "GPU minor {minor} cannot be assigned to {job_id:?} in state {other:?}"
                    ));
                }
                None => return Err(format!("unknown GPU minor {minor}")),
            }
        }
        for &minor in device_minors {
            guard.slots.insert(minor, GpuSlotState::Assigned(job_id));
        }
        Ok(())
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.job_brokers.insert(job_id, broker_socket);
    }

    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        let (slots_marked_dirty, broker_path) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let mut dirty = 0usize;
            for state in guard.slots.values_mut() {
                if matches!(state, GpuSlotState::Assigned(assigned) if *assigned == job_id) {
                    *state = GpuSlotState::Dirty { reason };
                    dirty += 1;
                }
            }
            let broker = guard.job_brokers.remove(&job_id);
            guard.cleanups_completed = guard.cleanups_completed.saturating_add(1);
            (dirty, broker)
        };

        let mut brokers_detached = 0usize;
        if let Some(socket_path) = broker_path {
            // Probe broker socket asynchronously off the critical exit/fence path so a
            // wedged `rvisor-warden-gpuio` Unix socket can never block self-fencing or
            // sandbox cleanup; the broker automatically tears down host descriptors once
            // the last attached warden disconnects.
            #[cfg(target_os = "linux")]
            if socket_path.exists() {
                let path = socket_path;
                let _ = std::thread::Builder::new()
                    .name("gpuio-detach".into())
                    .spawn(move || {
                        if let Ok(client) = rvisor_warden_gpuio::BrokerClient::connect(&path) {
                            let _ = client.ping(1);
                        }
                    });
            }
            #[cfg(not(target_os = "linux"))]
            let _ = &socket_path;
            brokers_detached = 1;
        }

        GpuCleanupReport {
            job_id,
            slots_marked_dirty,
            brokers_detached,
        }
    }

    fn on_worker_drain(&self) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.drains_notified = guard.drains_notified.saturating_add(1);
        guard
            .slots
            .values()
            .filter(|st| matches!(st, GpuSlotState::Dirty { .. }))
            .count()
    }
}

/// Worker-owned handle wrapping a pluggable [`GpuScrubAdapter`].
#[derive(Clone, Debug)]
pub struct GpuCleanupHook {
    adapter: Arc<dyn GpuScrubAdapter>,
}

impl GpuCleanupHook {
    pub fn new(adapter: Arc<dyn GpuScrubAdapter>) -> Self {
        Self { adapter }
    }

    pub fn default_for_gpu_count(gpu_count: u16) -> Self {
        Self::new(Arc::new(DefaultGpuCleanupAdapter::new(gpu_count)))
    }

    pub fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        self.adapter.on_job_assign(job_id, device_minors)
    }

    pub fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        self.adapter.register_gpuio_broker(job_id, broker_socket);
    }

    pub fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        self.adapter.on_job_cleanup(job_id, reason)
    }

    pub fn on_worker_drain(&self) -> usize {
        self.adapter.on_worker_drain()
    }
}

/// Combined cross-swath hook bundle held by `WorkerShared`.
#[derive(Clone, Debug)]
pub struct WorkerHooks {
    pub tls_signer: Arc<TlsSignerHook>,
    pub gpu_cleanup: GpuCleanupHook,
}

impl WorkerHooks {
    pub fn default_for_gpu_count(gpu_count: u16) -> Self {
        Self {
            tls_signer: Arc::new(TlsSignerHook::default()),
            gpu_cleanup: GpuCleanupHook::default_for_gpu_count(gpu_count),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    struct EchoBackend;

    impl TlsSignerBackend for EchoBackend {
        fn sign_with_key(
            &self,
            _job_id: JobId,
            key_id: TlsKeyId,
            scheme: TlsSignatureScheme,
            key_material: &[u8],
            verify_payload: &[u8],
        ) -> Result<Vec<u8>, TlsSignError> {
            let mut out = Vec::new();
            out.extend_from_slice(&key_id.0.to_le_bytes());
            out.extend_from_slice(&scheme.wire_id().to_le_bytes());
            out.push(key_material.len() as u8);
            out.push(verify_payload.len() as u8);
            Ok(out)
        }
    }

    fn valid_sha256_verify_payload() -> Vec<u8> {
        let mut buf = Vec::with_capacity(TLS13_VERIFY_PAYLOAD_LEN_SHA256);
        buf.extend_from_slice(&TLS13_SERVER_VERIFY_PREFIX);
        buf.extend_from_slice(&[0x5Au8; 32]);
        buf
    }

    #[test]
    fn tls_signer_hook_redacts_debug_validates_context_rate_limits_and_revokes() {
        let secret = b"super-secret-pkcs8-private-key-material".to_vec();
        let mat = RedactedKeyMaterial::new(secret);
        let mat_dbg = format!("{mat:?}");
        assert!(mat_dbg.contains("REDACTED"));
        assert!(!mat_dbg.contains("super-secret"));

        let hook = TlsSignerHook::new(
            TlsSignRateLimit {
                burst: 2,
                refill_per_sec: 1,
            },
            Arc::new(EchoBackend),
        );
        let job_a = JobId::new(1, 10);
        let job_b = JobId::new(1, 11);
        hook.register_key(job_a, TlsKeyId(1), TlsSignatureScheme::Ed25519, mat);

        let hook_dbg = format!("{hook:?}");
        assert!(!hook_dbg.contains("super-secret"));
        assert!(hook_dbg.contains("registered_keys: 1"));

        let payload = valid_sha256_verify_payload();
        let t0 = Instant::now();

        // Wrong context rejected.
        assert_eq!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                b"arbitrary-non-tls-message",
                t0,
            ),
            Err(TlsSignError::InvalidSigningContext)
        );
        // Cross-job access rejected.
        assert_eq!(
            hook.sign_certificate_verify_at(
                job_b,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0,
            ),
            Err(TlsSignError::UnknownKey)
        );
        // Wrong scheme rejected.
        assert_eq!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
                &payload,
                t0,
            ),
            Err(TlsSignError::SchemeMismatch)
        );

        // Burst of 2 succeeds, 3rd at t0 is rate-limited, then 1s later succeeds.
        assert!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0,
            )
            .is_ok()
        );
        assert!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0,
            )
            .is_ok()
        );
        assert_eq!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0,
            ),
            Err(TlsSignError::RateLimited)
        );
        assert!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0 + Duration::from_secs(1),
            )
            .is_ok()
        );

        // Revoking job_a removes key and blocks subsequent signing.
        assert_eq!(hook.revoke_job_keys(job_a), 1);
        assert_eq!(hook.registered_key_count(), 0);
        assert_eq!(
            hook.sign_certificate_verify_at(
                job_a,
                TlsKeyId(1),
                TlsSignatureScheme::Ed25519,
                &payload,
                t0 + Duration::from_secs(2),
            ),
            Err(TlsSignError::UnknownKey)
        );
    }

    #[test]
    fn gpu_cleanup_hook_marks_freed_slots_dirty_until_scrubbed() {
        let adapter = Arc::new(DefaultGpuCleanupAdapter::new(2));
        let hook = GpuCleanupHook::new(Arc::clone(&adapter) as Arc<dyn GpuScrubAdapter>);
        let job = JobId::new(2, 5);
        let next_job = JobId::new(2, 6);

        hook.on_job_assign(job, &[0]).unwrap();
        hook.register_gpuio_broker(job, PathBuf::from("/nonexistent/gpuio-test.sock"));
        assert_eq!(adapter.slot_state(0), Some(GpuSlotState::Assigned(job)));
        assert_eq!(adapter.slot_state(1), Some(GpuSlotState::Clean));

        // Slot 0 cannot be double-assigned.
        assert!(hook.on_job_assign(next_job, &[0]).is_err());

        // Cleanup marks slot 0 dirty and detaches broker tracking.
        let report = hook.on_job_cleanup(job, GpuCleanupReason::SandboxExited);
        assert_eq!(report.slots_marked_dirty, 1);
        assert_eq!(report.brokers_detached, 1);
        assert_eq!(adapter.dirty_slots(), vec![0]);

        // Dirty slot 0 cannot be reassigned until scrubbed clean.
        assert!(hook.on_job_assign(next_job, &[0]).is_err());
        assert_eq!(hook.on_worker_drain(), 1);
        assert_eq!(adapter.drains_notified(), 1);

        adapter.complete_scrub(0).unwrap();
        assert!(adapter.dirty_slots().is_empty());
        hook.on_job_assign(next_job, &[0]).unwrap();
    }
}
