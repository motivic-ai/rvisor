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
//! - [`SpecValidatorHook`] / [`BlobSpecValidator`] / [`ReadOnlyLocalDirSpecValidator`]:
//!   optional admission-time spec validation seam refusing `ImageBuildSpec` (`RVBS`)
//!   blobs via O(1) bounded header inspection before reserving capacity or spawning
//!   a warden.
//! - [`SnapshotCommittedHook`]: off-loop notification seam fired strictly when
//!   a snapshot commits (consumed by storage's `FamilyRegistry` / GC).
//! - [`JobLifecycleHook`] / [`JobSpawnContext`]: composable per-job lifecycle
//!   seam invoked after a warden or bare process exists (with known `pid` and
//!   `uid`) and strictly before `StartColdBoot` / `StartFromManifest`, plus an
//!   idempotent `on_exit_committed` teardown on every job-ending path.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::File;
use std::io::{self, ErrorKind, Read, Seek, SeekFrom, Write};
#[cfg(target_os = "linux")]
use std::os::fd::OwnedFd;
#[cfg(target_os = "linux")]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
#[cfg(target_os = "linux")]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_blob::{
    BlobError, BlobStore, ENVELOPE_HEADER_LEN, ENVELOPE_MAGIC, ENVELOPE_VERSION, IndexKind,
    LocalDirStore, MIN_ENVELOPE_VERSION, format_key,
};
use rvisor_protocol::{
    Attempt, BlobId, JobId, JobRuntime, PlacementEpoch, RefusalReason, SnapshotMode, SnapshotParts,
    SpawnItem, SpawnSource, TenantId,
};
use rvisor_warden_gpu::nvidia::GpuUuid;
use rvisor_warden_gpu::scrub::{
    CleanMarkStore, CleanMarkStoreError, FileCleanMarkStore, GpuHealthChecker, GpuLeaseState,
    GpuScrubManager, GpuScrubber, GpuSlotKey, HealthError, HealthReport, ScrubError,
    ScrubManagerError, ScrubReport,
};

/// 4-byte payload magic identifying an `ImageBuildSpec` inside an
/// [`rvisor_blob::IndexEnvelope`] of kind [`IndexKind::Spec`] (`"RVBS"`).
pub const IMAGE_BUILD_SPEC_MAGIC: [u8; 4] = *b"RVBS";

/// Upper bound on `ref_count` accepted during O(1) spec-envelope header inspection
/// so hostile or corrupt blobs claiming huge reference tables are rejected immediately.
pub const MAX_SPEC_ENVELOPE_REFS: u32 = 16_384;

/// Outcome of validating the fixed 16-byte [`rvisor_blob::IndexEnvelope`] header
/// for `ImageBuildSpec` (`RVBS`) detection.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SpecHeaderCheck {
    /// Valid `IndexKind::Spec` envelope with at least 4 payload bytes beginning at `offset`.
    InspectMagicAt(u64),
    /// Valid envelope that cannot be an `ImageBuildSpec` (non-`Spec` kind or payload < 4 bytes).
    NotImageBuildSpec,
    /// Header is truncated, corrupt, unsupported version, non-zero flags, or exceeds bounds.
    Malformed,
}

fn parse_spec_envelope_header(
    header: &[u8; ENVELOPE_HEADER_LEN],
    total_len: u64,
) -> SpecHeaderCheck {
    if header[0..4] != ENVELOPE_MAGIC {
        return SpecHeaderCheck::Malformed;
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    if !(MIN_ENVELOPE_VERSION..=ENVELOPE_VERSION).contains(&version) {
        return SpecHeaderCheck::Malformed;
    }
    let Ok(kind) = IndexKind::from_u16(u16::from_le_bytes([header[6], header[7]])) else {
        return SpecHeaderCheck::Malformed;
    };
    let ref_count = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let flags = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    if flags != 0 || ref_count > MAX_SPEC_ENVELOPE_REFS {
        return SpecHeaderCheck::Malformed;
    }
    let Some(refs_bytes) = u64::from(ref_count).checked_mul(BlobId::WIRE_LEN as u64) else {
        return SpecHeaderCheck::Malformed;
    };
    let Some(payload_offset) = (ENVELOPE_HEADER_LEN as u64).checked_add(refs_bytes) else {
        return SpecHeaderCheck::Malformed;
    };
    if payload_offset > total_len {
        return SpecHeaderCheck::Malformed;
    }
    if kind != IndexKind::Spec {
        return SpecHeaderCheck::NotImageBuildSpec;
    }
    if total_len - payload_offset < IMAGE_BUILD_SPEC_MAGIC.len() as u64 {
        return SpecHeaderCheck::NotImageBuildSpec;
    }
    SpecHeaderCheck::InspectMagicAt(payload_offset)
}

/// Return `true` iff `raw_blob` is a valid [`rvisor_blob::IndexEnvelope`] with
/// [`IndexKind::Spec`] whose payload starts with [`IMAGE_BUILD_SPEC_MAGIC`] (`"RVBS"`).
///
/// Inspects the fixed header, reference entries, and leading 4 payload bytes
/// without allocating or copying the payload.
pub fn is_image_build_spec_envelope(raw_blob: &[u8]) -> bool {
    if raw_blob.len() < ENVELOPE_HEADER_LEN {
        return false;
    }
    let header: [u8; ENVELOPE_HEADER_LEN] = raw_blob[..ENVELOPE_HEADER_LEN]
        .try_into()
        .expect("fixed 16-byte header");
    let SpecHeaderCheck::InspectMagicAt(payload_offset_u64) =
        parse_spec_envelope_header(&header, raw_blob.len() as u64)
    else {
        return false;
    };
    let Ok(payload_offset) = usize::try_from(payload_offset_u64) else {
        return false;
    };
    // Validate every referenced BlobId in-place (zero allocation), matching `IndexEnvelope::decode`.
    let (ref_chunks, _) =
        raw_blob[ENVELOPE_HEADER_LEN..payload_offset].as_chunks::<{ BlobId::WIRE_LEN }>();
    for &arr in ref_chunks {
        let id = BlobId::from_bytes(arr);
        if id.is_zero() || id.tag.algorithm().is_err() {
            return false;
        }
    }
    raw_blob[payload_offset..].starts_with(&IMAGE_BUILD_SPEC_MAGIC)
}

fn extract_validated_spec_id(item: &SpawnItem) -> Result<Option<BlobId>, RefusalReason> {
    let spec_id = match item.source {
        SpawnSource::ColdBoot { spec } | SpawnSource::Bare { spec } => spec,
        SpawnSource::Manifest { spec, .. } => spec,
        SpawnSource::ImageBuild { .. } => return Ok(None),
    };
    if spec_id.is_zero() {
        return Ok(None);
    }
    if spec_id.tag.algorithm().is_err() || !spec_id.tag.is_index() {
        return Err(RefusalReason::InvalidSpec);
    }
    Ok(Some(spec_id))
}

/// Optional admission-time spec validator invoked before spawning a warden for a [`SpawnItem`].
///
/// Returning `Err(RefusalReason)` refuses the item immediately in `SpawnAdmitReply`
/// without allocating capacity, advancing placement watermarks, acquiring a pooled
/// warden, or spawning a warden process.
///
/// **Performance contract:** `validate_spawn` executes synchronously on the worker's
/// control-plane read loop (outside `WorkerShared::state` so background threads are not
/// blocked, though slow calls delay subsequent frames such as `LeaseRenewResponse`).
/// Implementations MUST perform only fast, bounded, O(1) local checks and MUST NOT
/// perform unbounded blob reads or remote network RPCs.
pub trait SpecValidatorHook: Send + Sync {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason>;
}

/// Ready-to-use [`SpecValidatorHook`] backed by any [`BlobStore`].
///
/// Performs O(1) bounded inspection (`head` + at most 20 bytes via `get_range`:
/// the 16-byte envelope header plus 4 payload magic bytes) on the spec [`BlobId`]
/// carried by [`SpawnSource::ColdBoot`] or non-zero `spec` in [`SpawnSource::Manifest`].
///
/// **Local-cache miss vs error semantics:**
/// - `Ok(None)` / `Err(BlobError::NotFound(_))`: spec is not cached locally yet -> `Ok(())`.
/// - `ImageBuildSpec` (`RVBS`), malformed/oversized envelope header, invalid blob tag, or
///   ANY non-`NotFound` [`BlobError`] (`Io`, `DigestMismatch`, `BlobIdMismatch`, etc.) ->
///   fails closed with `Err(RefusalReason::InvalidSpec)`.
#[derive(Clone)]
pub struct BlobSpecValidator {
    store: Arc<dyn BlobStore>,
}

impl fmt::Debug for BlobSpecValidator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlobSpecValidator")
            .field("store", &"<BlobStore>")
            .finish()
    }
}

impl BlobSpecValidator {
    /// Wrap a shared [`BlobStore`] handle.
    pub fn new(store: Arc<dyn BlobStore>) -> Self {
        Self { store }
    }

    /// Wrap any concrete [`BlobStore`] implementation (such as
    /// [`rvisor_blob::MemoryStore`] or [`LocalDirStore`]).
    pub fn from_store<S: BlobStore + 'static>(store: S) -> Self {
        Self {
            store: Arc::new(store),
        }
    }

    /// Open a [`LocalDirStore`] at `blob_dir` as a spec validator.
    pub fn from_local_dir(blob_dir: impl AsRef<Path>) -> Result<Self, BlobError> {
        let store = LocalDirStore::open(blob_dir)?;
        Ok(Self::from_store(store))
    }
}

impl SpecValidatorHook for BlobSpecValidator {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason> {
        let Some(spec_id) = extract_validated_spec_id(item)? else {
            return Ok(());
        };
        let total_len = match self.store.head(&spec_id) {
            Ok(Some(meta)) => meta.size,
            Ok(None) | Err(BlobError::NotFound(_)) => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        if total_len < ENVELOPE_HEADER_LEN as u64 {
            return Err(RefusalReason::InvalidSpec);
        }
        let header_bytes = match self.store.get_range(&spec_id, 0, ENVELOPE_HEADER_LEN) {
            Ok(bytes) => bytes,
            Err(BlobError::NotFound(_)) => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        let Ok(header): Result<[u8; ENVELOPE_HEADER_LEN], _> = header_bytes.try_into() else {
            return Err(RefusalReason::InvalidSpec);
        };
        match parse_spec_envelope_header(&header, total_len) {
            SpecHeaderCheck::Malformed => Err(RefusalReason::InvalidSpec),
            SpecHeaderCheck::NotImageBuildSpec => Ok(()),
            SpecHeaderCheck::InspectMagicAt(payload_offset) => {
                match self
                    .store
                    .get_range(&spec_id, payload_offset, IMAGE_BUILD_SPEC_MAGIC.len())
                {
                    Ok(magic) if magic.as_slice() == IMAGE_BUILD_SPEC_MAGIC => {
                        Err(RefusalReason::InvalidSpec)
                    }
                    Ok(magic) if magic.len() == IMAGE_BUILD_SPEC_MAGIC.len() => Ok(()),
                    Ok(_) => Err(RefusalReason::InvalidSpec),
                    Err(BlobError::NotFound(_)) => Ok(()),
                    Err(_) => Err(RefusalReason::InvalidSpec),
                }
            }
        }
    }
}

/// Lightweight, strictly read-only [`SpecValidatorHook`] inspecting
/// `<blob_dir>/i/<64-hex>` directly via `File::open` + bounded `seek`/`read_exact`
/// (at most 20 bytes total, zero directory creation, safe on read-only mounts).
///
/// Installed automatically by `worker::run` when `WorkerConfig::spec_validator` is `None`.
///
/// **Local-cache miss vs error semantics:**
/// - `ErrorKind::NotFound`: spec blob is not cached locally yet -> `Ok(())`.
/// - `ImageBuildSpec` (`RVBS`), malformed/oversized header, invalid blob tag, or any
///   non-`NotFound` I/O error -> fails closed with `Err(RefusalReason::InvalidSpec)`.
#[derive(Clone, Debug)]
pub struct ReadOnlyLocalDirSpecValidator {
    blob_dir: PathBuf,
}

impl ReadOnlyLocalDirSpecValidator {
    /// Create a read-only local spec validator rooted at `blob_dir`.
    pub fn new(blob_dir: impl Into<PathBuf>) -> Self {
        Self {
            blob_dir: blob_dir.into(),
        }
    }

    fn inspect_file(mut file: File) -> io::Result<Result<(), RefusalReason>> {
        let total_len = file.metadata()?.len();
        if total_len < ENVELOPE_HEADER_LEN as u64 {
            return Ok(Err(RefusalReason::InvalidSpec));
        }
        let mut header = [0u8; ENVELOPE_HEADER_LEN];
        file.read_exact(&mut header)?;
        match parse_spec_envelope_header(&header, total_len) {
            SpecHeaderCheck::Malformed => Ok(Err(RefusalReason::InvalidSpec)),
            SpecHeaderCheck::NotImageBuildSpec => Ok(Ok(())),
            SpecHeaderCheck::InspectMagicAt(payload_offset) => {
                file.seek(SeekFrom::Start(payload_offset))?;
                let mut magic = [0u8; 4];
                file.read_exact(&mut magic)?;
                if magic == IMAGE_BUILD_SPEC_MAGIC {
                    Ok(Err(RefusalReason::InvalidSpec))
                } else {
                    Ok(Ok(()))
                }
            }
        }
    }
}

impl SpecValidatorHook for ReadOnlyLocalDirSpecValidator {
    fn validate_spawn(&self, item: &SpawnItem) -> Result<(), RefusalReason> {
        let Some(spec_id) = extract_validated_spec_id(item)? else {
            return Ok(());
        };
        let key = format_key(&spec_id).map_err(|_| RefusalReason::InvalidSpec)?;
        let path = self.blob_dir.join(key);
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(_) => return Err(RefusalReason::InvalidSpec),
        };
        match Self::inspect_file(file) {
            Ok(res) => res,
            Err(_) => Err(RefusalReason::InvalidSpec),
        }
    }
}

/// Event delivered to [`SnapshotCommittedHook`] strictly after a snapshot
/// commits with [`rvisor_protocol::SnapshotStatus::Committed`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct SnapshotCommitEvent {
    pub job_id: JobId,
    /// Worker-local monotonically increasing snapshot identifier (`>= 1`),
    /// allocated from a dedicated atomic counter so committed `SnapshotRequest`s
    /// and background passes never collide with wire `correlation_id`s.
    pub snapshot_id: u64,
    pub epoch: PlacementEpoch,
    pub mode: SnapshotMode,
    pub manifest_blob_id: BlobId,
    pub captured_parts: SnapshotParts,
    pub duration_ms: u64,
}

/// Optional callback invoked off the control-plane read loop whenever a snapshot
/// commits cleanly (consumed by storage's `FamilyRegistry` / GC tracking).
pub trait SnapshotCommittedHook: Send + Sync {
    fn on_snapshot_committed(&self, event: SnapshotCommitEvent);
}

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
    /// Return recovered jobs for the hook to guard, or install the barrier in the adapter itself.
    fn recover(&self, recovery: io::Result<HashSet<JobId>>) -> io::Result<HashSet<JobId>> {
        recovery
    }

    /// Record assignment of GPU device minors to `job_id`.
    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String>;

    fn clean_slot_count(&self, _eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        0
    }

    /// Atomically acquire `count` `Clean` GPU slots for `job_id`, transitioning them
    /// to `Assigned` (and durably invalidating persisted clean marks before leasing).
    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let _ = (job_id, count, eligible);
        Err("GPU slot acquisition is not supported by this adapter".into())
    }

    /// Restore active GPU slot leases for a live job handed over during worker
    /// live self-upgrade, preventing the slots from being scrubbed or re-assigned
    /// while the handed-over sandbox is still running.
    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let _ = (job_id, slots);
        Err("GPU slot lease adoption is not supported by this adapter".into())
    }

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

fn minor_slot(minor: u32) -> GpuSlotKey {
    let mut bytes = [0; 16];
    bytes[12..].copy_from_slice(&minor.to_be_bytes());
    GpuSlotKey::whole_gpu(minor, GpuUuid::from_bytes(bytes))
}

impl GpuScrubAdapter for DefaultGpuCleanupAdapter {
    fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .slots
            .iter()
            .filter(|(minor, state)| {
                matches!(state, GpuSlotState::Clean) && eligible(&minor_slot(**minor))
            })
            .count()
    }

    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for &minor in device_minors {
            match guard.slots.get(&minor) {
                Some(GpuSlotState::Clean) => {}
                Some(other) => {
                    return Err(format!(
                        "GPU minor {minor} cannot be assigned to {job_id} in state {other:?}"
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

    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let needed = usize::from(count);
        if needed == 0 {
            return Ok(Vec::new());
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let minors: Vec<u32> = guard
            .slots
            .iter()
            .filter_map(|(&minor, state)| {
                (matches!(state, GpuSlotState::Clean) && eligible(&minor_slot(minor)))
                    .then_some(minor)
            })
            .take(needed)
            .collect();
        if minors.len() < needed {
            return Err(format!(
                "only {} clean GPU slot(s) available, need {needed}",
                minors.len()
            ));
        }
        let mut slots = Vec::with_capacity(needed);
        for minor in minors {
            guard.slots.insert(minor, GpuSlotState::Assigned(job_id));
            slots.push(minor_slot(minor));
        }
        Ok(slots)
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.job_brokers.insert(job_id, broker_socket);
    }

    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for slot in slots {
            match guard.slots.get(&slot.host_minor) {
                Some(GpuSlotState::Assigned(owner)) if *owner != job_id => {
                    return Err(format!(
                        "GPU minor {} is already assigned to {owner}, cannot adopt for {job_id}",
                        slot.host_minor
                    ));
                }
                Some(GpuSlotState::Faulted(reason)) => {
                    return Err(format!(
                        "GPU minor {} is faulted ({reason}), cannot adopt for {job_id}",
                        slot.host_minor
                    ));
                }
                Some(_) => {}
                None => return Err(format!("unknown GPU minor {}", slot.host_minor)),
            }
        }
        for slot in slots {
            guard
                .slots
                .insert(slot.host_minor, GpuSlotState::Assigned(job_id));
        }
        Ok(())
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

/// Teardown seam invoked by [`GpuCleanupHook`] to stop and clean up a sandbox's
/// confined `rvisor-warden-gpuio` broker and its device cgroup.
pub trait GpuBrokerCleaner: fmt::Debug + Send + Sync {
    /// Tear down any broker and device cgroup associated with `job_id`.
    ///
    /// Returns `Ok(true)` if a broker was cleaned up, `Ok(false)` if none was tracked.
    fn cleanup_job_broker(&self, job_id: JobId) -> Result<bool, String>;
}

/// Conservative default [`GpuScrubber`] used when `worker::run` initializes a
/// [`PersistedGpuScrubAdapter`] without an external hardware scrubber injected.
///
/// Fails with [`ScrubError::Transient`] so unverified cards remain `Dirty` until
/// an explicit hardware scrubber or operator recovery runs.
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DefaultHostGpuScrubber;

impl GpuScrubber for DefaultHostGpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
        Err(ScrubError::Transient(format!(
            "no hardware GPU scrubber configured for slot minor {}",
            slot.host_minor
        )))
    }
}

/// Conservative default [`GpuHealthChecker`] paired with [`DefaultHostGpuScrubber`].
#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct DefaultHostGpuHealthChecker;

impl GpuHealthChecker for DefaultHostGpuHealthChecker {
    fn check_health(&mut self, slot: &GpuSlotKey) -> Result<HealthReport, HealthError> {
        Err(HealthError::new(format!(
            "no hardware GPU health checker configured for slot minor {}",
            slot.host_minor
        )))
    }
}

#[derive(Clone)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct CommandGpuScrubber {
    pub worker_binary: PathBuf,
    pub command: PathBuf,
    pub timeout: Duration,
    pub stop: Arc<AtomicBool>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub temp_root: PathBuf,
}

#[cfg(target_os = "linux")]
struct ScrubTempDir(PathBuf);

#[cfg(target_os = "linux")]
impl ScrubTempDir {
    fn create(root: &Path, uid: Option<u32>, gid: Option<u32>) -> io::Result<Self> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::AtomicU64;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        std::fs::create_dir_all(root)?;
        if uid.is_some_and(|u| u != 0) && current_process_uid() == 0 {
            let _ = std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o711));
        }
        let seq = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = root.join(format!("scrub-{}-{seq}", std::process::id()));
        std::fs::create_dir(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        if (uid.is_some() || gid.is_some()) && current_process_uid() == 0 {
            rustix::fs::chown(
                &dir,
                uid.map(rustix::fs::Uid::from_raw),
                gid.map(rustix::fs::Gid::from_raw),
            )
            .map_err(|e| io::Error::from_raw_os_error(e.raw_os_error()))?;
        }
        Ok(Self(dir))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

#[cfg(target_os = "linux")]
impl Drop for ScrubTempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(target_os = "linux")]
const SCRUB_REAP_TIMEOUT: Duration = Duration::from_secs(1);

#[cfg(target_os = "linux")]
struct ScrubChild(Option<Child>);

#[cfg(target_os = "linux")]
impl ScrubChild {
    // A successful group signal queues SIGKILL. A surviving descendant can still
    // hold a descriptor until it exits. Zombies have already closed theirs.
    fn group_quiescent(group: rustix::process::Pid) -> io::Result<bool> {
        use rustix::process::test_kill_process_group;
        match test_kill_process_group(group) {
            Err(rustix::io::Errno::SRCH) => return Ok(true),
            result => result?,
        }
        let pgid = group.as_raw_nonzero().to_string();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if !entry
                .file_name()
                .as_encoded_bytes()
                .iter()
                .all(u8::is_ascii_digit)
            {
                continue;
            }
            let stat = match std::fs::read(entry.path().join("stat")) {
                Err(e)
                    if e.kind() == ErrorKind::NotFound
                        || e.raw_os_error() == Some(rustix::io::Errno::SRCH.raw_os_error()) =>
                {
                    continue;
                }
                result => result?,
            };
            // comm may contain spaces, closing parentheses and non-UTF8 bytes.
            let tail = stat.rsplit(|&c| c == b')').next().unwrap_or_default();
            let mut fields = tail
                .split(|c| c.is_ascii_whitespace())
                .filter(|s| !s.is_empty());
            let state = fields.next();
            if fields.nth(1) == Some(pgid.as_bytes()) && !matches!(state, Some(b"Z" | b"X" | b"x"))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn kill_and_reap(&mut self) -> io::Result<ExitStatus> {
        use rustix::process::{Pid, Signal, kill_process_group};
        let mut child = self.0.take().expect("child still owned");
        let group = Pid::from_child(&child);
        let kill = kill_process_group(group, Signal::KILL);
        if kill.is_err() {
            let _ = child.kill();
        }
        let deadline = Instant::now() + SCRUB_REAP_TIMEOUT;
        loop {
            if let Some(status) = child.try_wait()? {
                kill?;
                while !Self::group_quiescent(group)? {
                    if Instant::now() >= deadline {
                        return Err(io::Error::other(
                            "scrub command group still live after kill",
                        ));
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(io::Error::other(
                    "scrub command reap timed out after group kill",
                ));
            }
            thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for ScrubChild {
    fn drop(&mut self) {
        if self.0.is_some() {
            let _ = self.kill_and_reap();
        }
    }
}

struct LastOutputLine {
    verdict: String,
    matched: Option<usize>,
    nonblank: bool,
    last_clean: bool,
    line: Vec<u8>,
    last: String,
}

impl LastOutputLine {
    fn new(uuid: GpuUuid) -> Self {
        Self {
            verdict: format!("scrub: clean card={uuid}"),
            matched: Some(0),
            nonblank: false,
            last_clean: false,
            line: Vec::new(),
            last: String::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn append(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\n' {
                self.end_line();
                continue;
            }
            self.nonblank |= !matches!(b, b' ' | 9..=13);
            if let Some(i) = self.matched {
                self.matched = match self.verdict.as_bytes().get(i) {
                    Some(&expected) if expected == b => Some(i + 1),
                    None if i == self.verdict.len() && b == b' ' => Some(i + 1),
                    None if i > self.verdict.len() => Some(i),
                    _ => None,
                };
            }
            if self.line.len() < 4096 {
                self.line.push(b);
            }
        }
    }

    fn end_line(&mut self) {
        if self.nonblank {
            self.last_clean = self.matched.is_some_and(|n| n >= self.verdict.len());
            self.last = String::from_utf8_lossy(&self.line).into_owned();
        }
        self.line.clear();
        self.matched = Some(0);
        self.nonblank = false;
    }
}

impl CommandGpuScrubber {
    #[cfg(not(target_os = "linux"))]
    fn run(
        &self,
        _: &GpuSlotKey,
        _: &mut LastOutputLine,
        _: &mut Option<ExitStatus>,
    ) -> io::Result<()> {
        Err(io::Error::other("the GPU scrub command requires Linux"))
    }

    #[cfg(target_os = "linux")]
    fn run(
        &self,
        slot: &GpuSlotKey,
        line: &mut LastOutputLine,
        status: &mut Option<ExitStatus>,
    ) -> io::Result<()> {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        use std::os::unix::process::CommandExt;
        if slot.mig_gi_id.is_some() {
            return Err(io::Error::other(
                "the GPU scrub command cannot scrub a MIG slice",
            ));
        }
        let (mut reader, writer) = UnixStream::pair()?;
        reader.set_nonblocking(true)?;
        let writer = OwnedFd::from(writer);
        // Declare `_tmpdir` BEFORE `child` so Rust's reverse-drop order always kills and
        // reaps the scrub process group before removing its per-scrub `TMPDIR` (#2480).
        let tmpdir = ScrubTempDir::create(&self.temp_root, self.uid, self.gid)?;
        let start = Instant::now();
        let mut cmd = Command::new(&self.worker_binary);
        cmd.args(["--personality", "bare", "--exec"])
            .arg(&self.command)
            .arg(std::process::id().to_string())
            .arg("--")
            .arg(&self.command)
            .arg(slot.uuid.to_string())
            .env("TMPDIR", tmpdir.path())
            // With `noexec` in these a shell runs nothing and exits 0.
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(Stdio::from(writer.try_clone()?))
            .stderr(Stdio::from(writer));
        if let Some(gid) = self.gid {
            cmd.gid(gid);
        }
        if let Some(uid) = self.uid {
            cmd.uid(uid);
        }
        let mut child = ScrubChild(Some(cmd.spawn()?));
        let group = Pid::from_child(child.0.as_ref().unwrap());
        let exited = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
        let mut failure = None;
        let mut buf = [0; 8192];
        loop {
            if status.is_none() {
                failure = if self.stop.load(Ordering::Acquire) {
                    Some("worker shutting down")
                } else if start.elapsed() >= self.timeout {
                    Some("scrub command timed out")
                } else {
                    None
                };
                if failure.is_some() || waitid(WaitId::Pid(group), exited)?.is_some() {
                    *status = Some(child.kill_and_reap()?);
                }
            }
            // Snapshot queued output after exit: descendants may still hold the writer.
            if status.is_some() {
                reader.shutdown(std::net::Shutdown::Read)?;
            }
            match reader.read(&mut buf) {
                Ok(n) if n > 0 => {
                    line.append(&buf[..n]);
                    continue;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) if e.kind() != ErrorKind::WouldBlock => return Err(e),
                _ => {}
            }
            if let Some(status) = status {
                return match failure {
                    Some(reason) => Err(io::Error::other(reason)),
                    None if status.success() => Ok(()),
                    None => Err(io::Error::other("scrub command failed")),
                };
            }
            thread::sleep(
                Duration::from_millis(10).min(self.timeout.saturating_sub(start.elapsed())),
            );
        }
    }
}

impl GpuScrubber for CommandGpuScrubber {
    fn scrub(&mut self, slot: &GpuSlotKey) -> Result<ScrubReport, ScrubError> {
        let mut output = LastOutputLine::new(slot.uuid);
        let mut status = None;
        let result = self.run(slot, &mut output, &mut status);
        output.end_line();
        // Exit 0 alone is also what an interpreter that ran nothing answers.
        let result = match result {
            Ok(()) if !output.last_clean => Err(io::Error::other(
                "scrub command exited 0 without its clean line",
            )),
            result => result,
        };
        let status = status.map_or_else(|| "unavailable".into(), |s| s.to_string());
        let outcome = result
            .as_ref()
            .map_or_else(|e| e.to_string(), |_| "success".into());
        let message = format!("{outcome}; {status}; {}", output.last);
        let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrub {slot:?}: {message}");
        result
            .map(|()| ScrubReport::default())
            .map_err(|_| ScrubError::Transient(message))
    }
}

impl GpuHealthChecker for CommandGpuScrubber {
    fn check_health(&mut self, _: &GpuSlotKey) -> Result<HealthReport, HealthError> {
        Ok(HealthReport {
            canary_passed: true,
            uncorrectable_ecc_errors: 0,
        })
    }
}

struct ScrubChecks {
    scrubber: Box<dyn GpuScrubber + Send>,
    health_checker: Box<dyn GpuHealthChecker + Send>,
}

enum ScrubWake {
    Scan,
    Report(Option<Vec<GpuSlotKey>>),
}

fn read_scrub_report(
    eligible: Arc<impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static>,
    wake: mpsc::SyncSender<ScrubWake>,
    rx: &mpsc::Receiver<ScrubWake>,
    stopping: &AtomicBool,
) -> Option<Vec<GpuSlotKey>> {
    thread::spawn(move || {
        let report = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| eligible())).ok();
        let _ = wake.send(ScrubWake::Report(report));
    });
    while !stopping.load(Ordering::Acquire) {
        if let ScrubWake::Report(report) = rx.recv().ok()? {
            return report;
        }
    }
    None
}

pub(crate) struct ScrubThread {
    stop: Arc<AtomicBool>,
    wake: mpsc::SyncSender<ScrubWake>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Drop for ScrubThread {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.wake.try_send(ScrubWake::Scan);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

// An open failure disables both verification and writes for the entire worker run.
struct WorkerCleanMarks(Result<FileCleanMarkStore, CleanMarkStoreError>);

impl CleanMarkStore for WorkerCleanMarks {
    fn verify_clean_mark(&self, slot: &GpuSlotKey, boot: &str) -> Option<u64> {
        self.0.as_ref().ok()?.verify_clean_mark(slot, boot)
    }
    fn write_clean_mark(
        &mut self,
        slot: &GpuSlotKey,
        boot: &str,
        generation: u64,
    ) -> Result<(), CleanMarkStoreError> {
        self.0
            .as_mut()
            .map_err(|e| e.clone())?
            .write_clean_mark(slot, boot, generation)
    }
    fn remove_clean_mark(&mut self, slot: &GpuSlotKey) -> Result<(), CleanMarkStoreError> {
        self.0
            .as_mut()
            .map_err(|e| e.clone())?
            .remove_clean_mark(slot)
    }
}

struct PersistedGpuScrubState {
    manager: GpuScrubManager<WorkerCleanMarks>,
    hold: Option<String>,
    changes: u64,
    scrub_wake: Option<mpsc::SyncSender<ScrubWake>>,
    recovered_brokers: HashSet<JobId>,
    minor_to_slots: BTreeMap<u32, Vec<GpuSlotKey>>,
    /// Slots actively leased to handed-over jobs whose clean mark was already
    /// removed by the outgoing (blue) worker before live-upgrade cutover.
    adopted_leases: HashMap<GpuSlotKey, JobId>,
    job_slots: HashMap<JobId, Vec<GpuSlotKey>>,
    job_brokers: HashMap<JobId, PathBuf>,
    cleanups_completed: u64,
    drains_notified: u64,
}

impl PersistedGpuScrubState {
    fn unavailable(&self) -> Option<&str> {
        self.hold.as_deref().or_else(|| {
            (!self.recovered_brokers.is_empty()).then_some("waiting for recovered GPU jobs")
        })
    }

    fn check_acquisition(&self, job: JobId) -> Result<(), String> {
        if self.job_slots.contains_key(&job) {
            return Err(unfinished_cleanup(job));
        }
        self.unavailable()
            .map_or(Ok(()), |reason| Err(reason.to_owned()))
    }

    fn assign(&mut self, slots: &[GpuSlotKey], job: JobId) -> Result<(), ScrubManagerError> {
        for (index, slot) in slots.iter().enumerate() {
            if let Err(err) = self.manager.assign(slot, job) {
                for previous in &slots[..index] {
                    if let Err(err) = self.manager.release_on_crash(previous, job) {
                        let _ = writeln!(
                            io::stderr(),
                            "rvisor-worker: GPU slot {previous:?} rollback: {err}"
                        );
                    }
                }
                if index > 0 {
                    self.wake();
                }
                return Err(err);
            }
        }
        if !slots.is_empty() {
            self.job_slots.insert(job, slots.to_vec());
        }
        Ok(())
    }

    fn dirty_unadopted(&self, slot: &GpuSlotKey) -> bool {
        !self.adopted_leases.contains_key(slot)
            && self
                .manager
                .state(slot)
                .is_some_and(GpuLeaseState::is_dirty)
    }

    fn wake(&mut self) {
        self.changes = self.changes.wrapping_add(1);
        if let Some(wake) = &self.scrub_wake {
            let _ = wake.try_send(ScrubWake::Scan);
        }
    }
}

/// Crash-safe [`GpuScrubAdapter`] backed by
/// [`rvisor_warden_gpu::scrub::GpuScrubManager`]`<`[`FileCleanMarkStore`]`>` (Issue `#70`).
///
/// Every slot starts [`GpuLeaseState::Dirty`] after a worker crash or restart unless a
/// verified clean mark for the current host boot exists on disk, and clean marks are
/// durably removed **before** leasing a slot to a tenant.
pub struct PersistedGpuScrubAdapter {
    inner: Mutex<PersistedGpuScrubState>,
    checks: Mutex<ScrubChecks>,
}

impl fmt::Debug for PersistedGpuScrubAdapter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let assignable = guard.manager.assignable_slots().len();
        let faulted = guard.manager.faulted_slots().len();
        f.debug_struct("PersistedGpuScrubAdapter")
            .field("assignable_slots", &assignable)
            .field("faulted_slots", &faulted)
            .field("tracked_jobs", &guard.job_slots.len())
            .field("tracked_brokers", &guard.job_brokers.len())
            .field("cleanups_completed", &guard.cleanups_completed)
            .field("drains_notified", &guard.drains_notified)
            .finish()
    }
}

impl PersistedGpuScrubAdapter {
    /// Open or initialize persisted clean-mark state under `mark_dir` for `slots` and `boot_id`.
    ///
    /// Slots without a matching persisted clean mark for `boot_id` start `Dirty` and must be
    /// scrubbed via [`Self::scrub_slot`] or [`Self::scrub_all_dirty`] before assignment.
    pub fn open(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        mark_dir: impl Into<PathBuf>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Result<Self, CleanMarkStoreError> {
        let store = FileCleanMarkStore::new(mark_dir)?;
        Ok(Self::with_store(
            slots,
            boot_id,
            Ok(store),
            scrubber,
            health_checker,
        ))
    }

    pub(crate) fn open_for_worker(
        slots: Vec<GpuSlotKey>,
        mark_dir: PathBuf,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Self {
        let store = FileCleanMarkStore::new(mark_dir).and_then(|store| {
            let clear = || -> io::Result<()> {
                for entry in std::fs::read_dir(store.dir())? {
                    let path = entry?.path();
                    if path.extension().is_some_and(|ext| ext == "clean") {
                        std::fs::remove_file(path)?;
                    }
                }
                Ok(())
            };
            clear().map_err(|e| {
                CleanMarkStoreError::new(format!("clear {}: {e}", store.dir().display()))
            })?;
            Ok(store)
        });
        Self::with_store(slots, Self::host_boot_id(), store, scrubber, health_checker)
    }

    fn with_store(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        store: Result<FileCleanMarkStore, CleanMarkStoreError>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
    ) -> Self {
        let slot_vec: Vec<GpuSlotKey> = slots.into_iter().collect();
        let mut minor_to_slots: BTreeMap<u32, Vec<GpuSlotKey>> = BTreeMap::new();
        for &slot in &slot_vec {
            let entries = minor_to_slots.entry(slot.host_minor).or_default();
            if !entries.contains(&slot) {
                entries.push(slot);
            }
        }
        let hold = store.as_ref().err().map(ToString::to_string);
        let manager = GpuScrubManager::new(slot_vec, boot_id, WorkerCleanMarks(store));
        Self {
            inner: Mutex::new(PersistedGpuScrubState {
                manager,
                hold,
                changes: 0,
                scrub_wake: None,
                recovered_brokers: HashSet::new(),
                minor_to_slots,
                adopted_leases: HashMap::new(),
                job_slots: HashMap::new(),
                job_brokers: HashMap::new(),
                cleanups_completed: 0,
                drains_notified: 0,
            }),
            checks: Mutex::new(ScrubChecks {
                scrubber,
                health_checker,
            }),
        }
    }

    pub(crate) fn recover(&self, recovery: io::Result<HashSet<JobId>>) {
        let mut state = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let available = state.unavailable().is_none();
        match recovery {
            Ok(jobs) => state.recovered_brokers = jobs,
            Err(err) => {
                state.hold.get_or_insert_with(|| err.to_string());
            }
        }
        if available != state.unavailable().is_none() {
            state.wake();
        }
        if let Some(reason) = &state.hold {
            let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrubbing held: {reason}");
        }
    }

    /// Each pass lists dirty slots, then scrubs those that a fresh report gives.
    pub(crate) fn start_scrubbing(
        self: &Arc<Self>,
        stop: Arc<AtomicBool>,
        eligible: impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static,
    ) -> io::Result<ScrubThread> {
        self.start_scrubbing_with_log(stop, eligible, io::stderr())
    }

    fn start_scrubbing_with_log(
        self: &Arc<Self>,
        stop: Arc<AtomicBool>,
        eligible: impl Fn() -> Vec<GpuSlotKey> + Send + Sync + 'static,
        mut log: impl Write + Send + 'static,
    ) -> io::Result<ScrubThread> {
        let (wake, rx) = mpsc::sync_channel(1);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .scrub_wake = Some(wake.clone());
        let adapter = Arc::clone(self);
        let stopping = Arc::clone(&stop);
        let report_wake = wake.clone();
        let eligible = Arc::new(eligible);
        let thread = thread::Builder::new()
            .name("gpu-scrub".into())
            .spawn(move || {
                struct HoldOnExit<'a>(&'a PersistedGpuScrubAdapter, &'a AtomicBool);
                impl Drop for HoldOnExit<'_> {
                    fn drop(&mut self) {
                        if !self.1.load(Ordering::Acquire) {
                            self.0.recover(Err(io::Error::other(
                                "scrub thread stopped unexpectedly",
                            )));
                        }
                    }
                }
                let _hold = HoldOnExit(&adapter, &stopping);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut failed = BTreeSet::new();
                    let mut refused = BTreeSet::new();
                    let mut last_listed = None;
                    while !stopping.load(Ordering::Acquire) {
                        let (changes, mut listed) = adapter.dirty_slots_since(last_listed);
                        last_listed = Some(changes);
                        listed.retain(|slot| !failed.contains(slot));
                        if listed.is_empty() {
                            if rx.recv().is_err() {
                                return;
                            }
                            continue;
                        }
                        let Some(report) = read_scrub_report(
                            eligible.clone(), report_wake.clone(), &rx, &stopping,
                        ) else {
                            return;
                        };
                        refused.retain(|slot| !report.contains(slot));
                        for &slot in &listed {
                            if stopping.load(Ordering::Acquire) {
                                return;
                            }
                            if !report.contains(&slot) {
                                if refused.insert(slot) {
                                    let _ = writeln!(
                                        log,
                                        "rvisor-worker: GPU slot {slot:?}: the driver's report does not give it; it is not scrubbed"
                                    );
                                }
                                continue;
                            }
                            let guard = adapter.inner.lock().unwrap_or_else(|e| e.into_inner());
                            if guard.changes != changes {
                                break;
                            }
                            if guard.unavailable().is_some() || !guard.dirty_unadopted(&slot) {
                                continue;
                            }
                            match adapter.scrub_with_guard(&slot, guard) {
                                Ok(state) if !state.is_dirty() => {}
                                result => {
                                    if let Err(err) = result {
                                        let _ = writeln!(
                                            log,
                                            "rvisor-worker: GPU slot {slot:?}: {err}"
                                        );
                                    }
                                    failed.insert(slot);
                                }
                            }
                        }
                    }
                }));
            })?;
        Ok(ScrubThread {
            stop,
            wake,
            thread: Some(thread),
        })
    }

    /// Read the current Linux host boot UUID from `/proc/sys/kernel/random/boot_id`,
    /// falling back to `"unknown-boot"` when unavailable.
    pub fn host_boot_id() -> String {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "unknown-boot".to_owned())
    }

    /// Inspect the current [`GpuLeaseState`] of `slot`.
    pub fn slot_state(&self, slot: &GpuSlotKey) -> Option<GpuLeaseState> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&job_id) = guard.adopted_leases.get(slot) {
            return Some(GpuLeaseState::Assigned {
                job_id,
                generation: 0,
            });
        }
        guard.manager.state(slot).cloned()
    }

    /// Return all slots currently in [`GpuLeaseState::Clean`].
    pub fn assignable_slots(&self) -> Vec<GpuSlotKey> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.unavailable().is_some() {
            return Vec::new();
        }
        guard
            .manager
            .assignable_slots()
            .into_iter()
            .filter(|slot| !guard.adopted_leases.contains_key(slot))
            .collect()
    }

    /// Return all slots currently quarantined in [`GpuLeaseState::Faulted`].
    pub fn faulted_slots(&self) -> Vec<GpuSlotKey> {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .manager
            .faulted_slots()
    }

    /// Return all slots currently in [`GpuLeaseState::Dirty`] (excluding slots
    /// actively leased by handed-over jobs).
    pub fn dirty_slots(&self) -> Vec<GpuSlotKey> {
        self.dirty_slots_since(None).1
    }

    fn dirty_slots_since(&self, last_listed: Option<u64>) -> (u64, Vec<GpuSlotKey>) {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut dirty = Vec::new();
        if last_listed != Some(guard.changes) && guard.unavailable().is_none() {
            for slot in guard.minor_to_slots.values().flatten() {
                if guard.dirty_unadopted(slot) {
                    dirty.push(*slot);
                }
            }
        }
        (guard.changes, dirty)
    }

    /// Atomically assign `slots` to `job_id`, durably removing their clean marks before lease.
    pub fn assign_slots(
        &self,
        job_id: JobId,
        slots: &[GpuSlotKey],
    ) -> Result<(), ScrubManagerError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .check_acquisition(job_id)
            .map_err(|reason| ScrubManagerError::Store(CleanMarkStoreError::new(reason)))?;
        for slot in slots {
            if let Some(&owner) = guard.adopted_leases.get(slot) {
                return Err(ScrubManagerError::NotAssignable {
                    slot: *slot,
                    state: GpuLeaseState::Assigned {
                        job_id: owner,
                        generation: 0,
                    },
                });
            }
            match guard.manager.state(slot) {
                Some(GpuLeaseState::Clean { .. }) => {}
                Some(other) => {
                    return Err(ScrubManagerError::NotAssignable {
                        slot: *slot,
                        state: other.clone(),
                    });
                }
                None => return Err(ScrubManagerError::UnknownSlot(*slot)),
            }
        }
        guard.assign(slots, job_id)
    }

    /// Restore active GPU slot leases for a live job handed over during worker
    /// live self-upgrade.
    ///
    /// Prevents `slots` from being re-assigned to another job or scrubbed while
    /// the handed-over sandbox is still running. When `job_id` later exits on
    /// the green worker, [`GpuScrubAdapter::on_job_cleanup`] releases the
    /// adopted lease back to [`GpuLeaseState::Dirty`] awaiting scrub.
    pub fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        for slot in slots {
            if let Some(&owner) = guard.adopted_leases.get(slot)
                && owner != job_id
            {
                return Err(format!(
                    "GPU slot {slot:?} is already leased to {owner}, cannot adopt for {job_id}"
                ));
            }
            match guard.manager.state(slot) {
                Some(GpuLeaseState::Assigned { job_id: owner, .. }) if *owner != job_id => {
                    return Err(format!(
                        "GPU slot {slot:?} is already assigned to {owner}, cannot adopt for {job_id}"
                    ));
                }
                Some(GpuLeaseState::Faulted { reason }) => {
                    return Err(format!(
                        "GPU slot {slot:?} is faulted ({reason}), cannot adopt for {job_id}"
                    ));
                }
                Some(state @ (GpuLeaseState::Scrubbing | GpuLeaseState::HealthChecking)) => {
                    return Err(format!(
                        "GPU slot {slot:?} is in {state:?}, cannot adopt for {job_id}"
                    ));
                }
                Some(_) => {}
                None => return Err(format!("unknown GPU slot {slot:?}")),
            }
        }
        for (index, slot) in slots.iter().enumerate() {
            if guard.manager.state(slot).is_some_and(|st| st.is_clean()) {
                guard
                    .manager
                    .assign(slot, job_id)
                    .map_err(|e| e.to_string())?;
            } else if guard.manager.state(slot).is_some_and(|st| st.is_dirty()) {
                guard.adopted_leases.insert(*slot, job_id);
            }
            if index == 0 {
                guard.wake();
            }
            let entries = guard.job_slots.entry(job_id).or_default();
            if !entries.contains(slot) {
                entries.push(*slot);
            }
        }
        Ok(())
    }

    /// Scrub and health-check a single `Dirty` slot, persisting its clean mark on success.
    pub fn scrub_slot(&self, slot: &GpuSlotKey) -> Result<GpuLeaseState, ScrubManagerError> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(reason) = guard.unavailable() {
            return Err(ScrubManagerError::Store(CleanMarkStoreError::new(reason)));
        }
        if let Some(&job_id) = guard.adopted_leases.get(slot) {
            return Err(ScrubManagerError::InvalidTransition {
                slot: *slot,
                from: GpuLeaseState::Assigned {
                    job_id,
                    generation: 0,
                },
                attempted: "begin_scrub",
            });
        }
        self.scrub_with_guard(slot, guard)
    }

    fn scrub_with_guard(
        &self,
        slot: &GpuSlotKey,
        mut guard: MutexGuard<'_, PersistedGpuScrubState>,
    ) -> Result<GpuLeaseState, ScrubManagerError> {
        guard.manager.begin_scrub(slot)?;
        drop(guard);
        let mut checks = self.checks.lock().unwrap_or_else(|e| e.into_inner());
        let result = checks.scrubber.scrub(slot);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let state = guard.manager.finish_scrub(slot, result)?;
        if state != GpuLeaseState::HealthChecking {
            return Ok(state);
        }
        drop(guard);
        let health = checks.health_checker.check_health(slot);
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .manager
            .finish_health_check(slot, health)
    }

    /// Scrub and health-check every currently `Dirty` slot.
    pub fn scrub_all_dirty(&self) -> Vec<(GpuSlotKey, Result<GpuLeaseState, ScrubManagerError>)> {
        let dirty = self.dirty_slots();
        let mut results = Vec::with_capacity(dirty.len());
        for slot in dirty {
            results.push((slot, self.scrub_slot(&slot)));
        }
        results
    }

    /// Release a quarantined `Faulted` slot back to `Dirty` so it can be re-scrubbed.
    pub fn reclaim_faulted_for_rescrub(&self, slot: &GpuSlotKey) -> Result<(), ScrubManagerError> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let result = guard.manager.reclaim_faulted_for_rescrub(slot);
        if guard
            .manager
            .state(slot)
            .is_some_and(GpuLeaseState::is_dirty)
        {
            guard.wake();
        }
        result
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

impl GpuScrubAdapter for PersistedGpuScrubAdapter {
    fn recover(&self, recovery: io::Result<HashSet<JobId>>) -> io::Result<HashSet<JobId>> {
        PersistedGpuScrubAdapter::recover(self, recovery);
        Ok(HashSet::new())
    }

    fn clean_slot_count(&self, eligible: &dyn Fn(&GpuSlotKey) -> bool) -> usize {
        self.assignable_slots().into_iter().filter(eligible).count()
    }

    fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        let mut chosen: Vec<GpuSlotKey> = Vec::with_capacity(device_minors.len());
        for &minor in device_minors {
            let candidates = guard
                .minor_to_slots
                .get(&minor)
                .ok_or_else(|| format!("unknown GPU minor {minor}"))?;
            let clean_slot = candidates
                .iter()
                .find(|s| {
                    !chosen.contains(*s) && guard.manager.state(s).is_some_and(|st| st.is_clean())
                })
                .copied()
                .ok_or_else(|| {
                    format!("GPU minor {minor} has no Clean slot assignable to {job_id}")
                })?;
            chosen.push(clean_slot);
        }
        guard.assign(&chosen, job_id).map_err(|e| e.to_string())
    }

    fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        eligible: &dyn Fn(&GpuSlotKey) -> bool,
    ) -> Result<Vec<GpuSlotKey>, String> {
        let needed = usize::from(count);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_acquisition(job_id)?;
        if needed == 0 {
            return Ok(Vec::new());
        }
        let chosen: Vec<_> = guard
            .manager
            .assignable_slots()
            .into_iter()
            .filter(eligible)
            .take(needed)
            .collect();
        if chosen.len() < needed {
            return Err(format!(
                "only {} clean GPU slot(s) available for {job_id}, need {needed}",
                chosen.len()
            ));
        }
        guard.assign(&chosen, job_id).map_err(|e| e.to_string())?;
        Ok(chosen)
    }

    fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.job_brokers.insert(job_id, broker_socket);
    }

    fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        PersistedGpuScrubAdapter::adopt_leased_slots(self, job_id, slots)
    }

    fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slots = guard.job_slots.remove(&job_id).unwrap_or_default();
        let mut slots_marked_dirty = 0usize;
        for slot in slots {
            if guard.adopted_leases.get(&slot) == Some(&job_id) {
                guard.adopted_leases.remove(&slot);
                slots_marked_dirty += 1;
                continue;
            }
            let res = match reason {
                GpuCleanupReason::SandboxExited => guard.manager.release_on_exit(&slot, job_id),
                GpuCleanupReason::SandboxKilled
                | GpuCleanupReason::WorkerDrain
                | GpuCleanupReason::SelfFenced => guard.manager.release_on_kill(&slot, job_id),
                GpuCleanupReason::StartupFailed => guard.manager.release_on_crash(&slot, job_id),
            };
            if let Err(err) = res {
                let _ = writeln!(
                    io::stderr(),
                    "rvisor-worker: GPU slot {slot:?} release: {err}"
                );
            }
            if guard.manager.state(&slot).is_some_and(|s| s.is_dirty()) {
                slots_marked_dirty += 1;
            }
        }
        let recovered = guard.recovered_brokers.remove(&job_id);
        if slots_marked_dirty > 0 || recovered {
            guard.wake();
        }
        let brokers_detached = usize::from(guard.job_brokers.remove(&job_id).is_some());
        guard.cleanups_completed = guard.cleanups_completed.saturating_add(1);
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
            .minor_to_slots
            .values()
            .flatten()
            .filter(|slot| {
                !guard.adopted_leases.contains_key(slot)
                    && guard.manager.state(slot).is_some_and(|st| st.is_dirty())
            })
            .count()
    }
}

fn unfinished_cleanup(job: JobId) -> String {
    format!("earlier GPU cleanup for {job:?} has not finished")
}

/// Worker-owned handle wrapping a pluggable [`GpuScrubAdapter`] and an optional
/// [`GpuBrokerCleaner`] for confined `gpuio` broker + device cgroup teardown.
#[derive(Clone, Debug)]
pub struct GpuCleanupHook {
    models: Arc<HashMap<GpuUuid, String>>,
    adapter: Arc<dyn GpuScrubAdapter>,
    broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    broker_teardown: Arc<Mutex<()>>,
    failed_cleanups: Arc<Mutex<HashSet<JobId>>>,
    pending_cleanups: Arc<Mutex<HashMap<JobId, usize>>>,
    injected_recovered: Option<Arc<Mutex<HashSet<JobId>>>>,
}

/// A job's GPU cleanup under way: while one lives, no attempt of the job is admitted or leased.
pub(crate) struct PendingGpuCleanup {
    pending: Arc<Mutex<HashMap<JobId, usize>>>,
    job_id: JobId,
}

impl Drop for PendingGpuCleanup {
    fn drop(&mut self) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = pending.get_mut(&self.job_id) {
            *count -= 1;
            if *count == 0 {
                pending.remove(&self.job_id);
            }
        }
    }
}

impl GpuCleanupHook {
    pub fn new(adapter: Arc<dyn GpuScrubAdapter>) -> Self {
        Self {
            adapter,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner: None,
        }
    }

    pub(crate) fn recover_injected(&mut self, recovery: io::Result<HashSet<JobId>>) {
        match self.adapter.recover(recovery) {
            Ok(jobs) if !jobs.is_empty() => {
                self.injected_recovered = Some(Arc::new(Mutex::new(jobs)))
            }
            Ok(_) => {}
            Err(err) => {
                let _ = writeln!(io::stderr(), "rvisor-worker: GPU scrubbing held: {err}");
                self.adapter = Arc::new(DefaultGpuCleanupAdapter::new(0));
            }
        }
    }

    fn check_injected_recovery(&self) -> Result<(), String> {
        if self
            .injected_recovered
            .as_ref()
            .is_some_and(|jobs| !jobs.lock().unwrap_or_else(|e| e.into_inner()).is_empty())
        {
            return Err("waiting for recovered GPU jobs".into());
        }
        Ok(())
    }

    pub fn default_for_gpu_count(gpu_count: u16) -> Self {
        Self::new(Arc::new(DefaultGpuCleanupAdapter::new(gpu_count)))
    }

    /// Construct a production hook backed by [`PersistedGpuScrubAdapter`] (`FileCleanMarkStore`)
    /// and an optional [`GpuBrokerCleaner`] (e.g. [`crate::gpu_broker::GpuBrokerManager`]).
    pub fn persisted(
        slots: impl IntoIterator<Item = GpuSlotKey>,
        boot_id: impl Into<String>,
        mark_dir: impl Into<PathBuf>,
        scrubber: Box<dyn GpuScrubber + Send>,
        health_checker: Box<dyn GpuHealthChecker + Send>,
        broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    ) -> Result<(Self, Arc<PersistedGpuScrubAdapter>), CleanMarkStoreError> {
        let adapter = Arc::new(PersistedGpuScrubAdapter::open(
            slots,
            boot_id,
            mark_dir,
            scrubber,
            health_checker,
        )?);
        let hook = Self {
            adapter: Arc::clone(&adapter) as Arc<dyn GpuScrubAdapter>,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner,
        };
        Ok((hook, adapter))
    }

    /// Construct a production hook wrapping an already-opened [`PersistedGpuScrubAdapter`]
    /// and an optional [`GpuBrokerCleaner`] (e.g. [`crate::gpu_broker::GpuBrokerManager`]).
    pub fn with_persisted_adapter(
        adapter: Arc<PersistedGpuScrubAdapter>,
        broker_cleaner: Option<Arc<dyn GpuBrokerCleaner>>,
    ) -> Self {
        Self {
            adapter: adapter as Arc<dyn GpuScrubAdapter>,
            models: Arc::default(),
            broker_teardown: Arc::default(),
            failed_cleanups: Arc::default(),
            pending_cleanups: Arc::default(),
            injected_recovered: None,
            broker_cleaner,
        }
    }

    /// Attach a [`GpuBrokerCleaner`] invoked during [`Self::on_job_cleanup`].
    pub fn with_broker_cleaner(mut self, cleaner: Arc<dyn GpuBrokerCleaner>) -> Self {
        self.broker_cleaner = Some(cleaner);
        self
    }

    fn check_acquisition(&self, job: JobId) -> Result<(), String> {
        if self.cleanup_pending(job)
            || self
                .failed_cleanups
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&job)
        {
            return Err(unfinished_cleanup(job));
        }
        self.check_injected_recovery()
    }

    /// Taken under the lock that removes the job's entry from the worker's state and held
    /// through [`Self::on_job_cleanup`], so a cleanup never runs beside a later attempt.
    pub(crate) fn begin_cleanup(&self, job_id: JobId) -> PendingGpuCleanup {
        *self
            .pending_cleanups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(job_id)
            .or_default() += 1;
        PendingGpuCleanup {
            pending: Arc::clone(&self.pending_cleanups),
            job_id,
        }
    }

    pub(crate) fn cleanup_pending(&self, job_id: JobId) -> bool {
        self.pending_cleanups
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(&job_id)
    }

    pub fn on_job_assign(&self, job_id: JobId, device_minors: &[u32]) -> Result<(), String> {
        self.check_acquisition(job_id)?;
        self.adapter.on_job_assign(job_id, device_minors)
    }

    pub(crate) fn set_models(&mut self, models: HashMap<GpuUuid, String>) {
        self.models = Arc::new(models);
    }

    fn eligible(&self, kind: rvisor_protocol::GpuKind, slot: &GpuSlotKey) -> bool {
        kind == rvisor_protocol::GpuKind::ANY
            || self
                .models
                .get(&slot.uuid)
                .is_some_and(|model| kind.matches(model))
    }

    pub(crate) fn clean_slot_count(&self, kind: rvisor_protocol::GpuKind) -> usize {
        self.check_injected_recovery().map_or(0, |()| {
            self.adapter
                .clean_slot_count(&|slot| self.eligible(kind, slot))
        })
    }

    pub fn acquire_clean_slots(
        &self,
        job_id: JobId,
        count: u16,
        kind: rvisor_protocol::GpuKind,
    ) -> Result<Vec<GpuSlotKey>, String> {
        self.check_acquisition(job_id)?;
        self.adapter
            .acquire_clean_slots(job_id, count, &|slot| self.eligible(kind, slot))
    }

    pub fn adopt_leased_slots(&self, job_id: JobId, slots: &[GpuSlotKey]) -> Result<(), String> {
        self.check_acquisition(job_id)?;
        self.adapter.adopt_leased_slots(job_id, slots)
    }

    pub fn register_gpuio_broker(&self, job_id: JobId, broker_socket: PathBuf) {
        self.adapter.register_gpuio_broker(job_id, broker_socket);
    }

    pub fn on_job_cleanup(&self, job_id: JobId, reason: GpuCleanupReason) -> GpuCleanupReport {
        // Strict safety invariant: stop/reap the confined gpuio broker and remove its
        // device cgroup BEFORE releasing the GPU slot(s) to Dirty / scrubbing so no live
        // broker process still holds open device file descriptors during scrub.
        let mut broker_cleaned = false;
        if let Some(ref cleaner) = self.broker_cleaner {
            let _teardown = self
                .broker_teardown
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let result = cleaner.cleanup_job_broker(job_id);
            let mut failed = self
                .failed_cleanups
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match result {
                Ok(true) => {
                    failed.remove(&job_id);
                    broker_cleaned = true;
                }
                Ok(false) if !failed.contains(&job_id) => {}
                result => {
                    if let Err(err) = result {
                        failed.insert(job_id);
                        let _ = writeln!(
                            io::stderr(),
                            "rvisor-worker: confined gpuio broker cleanup failed for {job_id}: {err}"
                        );
                    }
                    return GpuCleanupReport {
                        job_id,
                        slots_marked_dirty: 0,
                        brokers_detached: 0,
                    };
                }
            }
        }
        let mut report = self.adapter.on_job_cleanup(job_id, reason);
        if let Some(jobs) = &self.injected_recovered {
            jobs.lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&job_id);
        }
        if broker_cleaned && report.brokers_detached == 0 {
            report.brokers_detached = 1;
        }
        report
    }

    pub fn on_worker_drain(&self) -> usize {
        self.adapter.on_worker_drain()
    }
}

/// Context passed to [`JobLifecycleHook::after_spawn`] once the job's process
/// (warden or bare supervisor) exists with a known OS process id and user id,
/// strictly before `StartColdBoot` or `StartFromManifest` is sent.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct JobSpawnContext {
    pub job_id: JobId,
    pub tenant_id: TenantId,
    pub attempt: Attempt,
    pub epoch: PlacementEpoch,
    pub pid: u32,
    pub uid: u32,
    pub cpu_millis: u32,
    pub memory_mib: u32,
    pub runtime: JobRuntime,
    pub is_prestarted_pool: bool,
}

/// Composable per-job lifecycle seam invoked by `rvisor-worker`.
///
/// Designed as the single extension point for per-job host setup and teardown:
/// - cgroup v2 isolation (`pids.max`, `memory.max`, `cpu.max`, `cgroup.kill`, issue #464)
/// - pager job registration/unregistration with `SO_PEERCRED` (`pid`, `uid`, issue #469)
/// - `gpuio` device cgroup attachment and cleanup (issue #331)
pub trait JobLifecycleHook: Send + Sync {
    /// Invoked after the job's process exists (whether freshly spawned or acquired
    /// from [`crate::pool::WardenPool`]) and strictly BEFORE `StartColdBoot` /
    /// `StartFromManifest` is sent to the warden.
    ///
    /// Returning `Err` fails startup cleanly: the worker kills and reaps the
    /// process, invokes [`Self::on_exit_committed`] across all hooks for cleanup,
    /// and records the startup failure so an uncapped or unregistered process never
    /// starts guest code.
    fn after_spawn(&self, ctx: &JobSpawnContext) -> io::Result<()>;

    /// Invoked when a job ends or its exit is committed, on every path that ends a
    /// job (normal exit, startup failure after `after_spawn`, terminate,
    /// self-fence/kill, restart-recovered exit, or abandoned/reaped process).
    ///
    /// Receives the exact `(job_id, attempt, epoch)` placement tuple so a delayed
    /// or repeated teardown for an older placement can never affect a newer live
    /// placement of the same `job_id`.
    ///
    /// Implementations MUST be idempotent: this may be called more than once for
    /// the same placement, or for a placement whose `after_spawn` failed or never ran.
    fn on_exit_committed(&self, job_id: JobId, attempt: u32, epoch: PlacementEpoch);
}

/// Return the effective UID of the current worker process (inherited by spawned
/// child processes) without `unsafe`, matching Linux `SO_PEERCRED`.
pub(crate) fn current_process_uid() -> u32 {
    #[cfg(target_os = "linux")]
    {
        rustix::process::geteuid().as_raw()
    }
    #[cfg(not(target_os = "linux"))]
    {
        0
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

        // Slot 0 cannot be double-assigned, and the refusal names the job by its text.
        let refused = hook.on_job_assign(next_job, &[0]).unwrap_err();
        assert!(
            refused.starts_with("GPU minor 0 cannot be assigned to job-0010000000000006 in state"),
            "{refused}"
        );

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

    #[test]
    fn is_image_build_spec_envelope_distinguishes_rvbs_from_cold_boot_and_other_kinds() {
        use rvisor_blob::{ColdBootSpec, IndexEnvelope, MemoryStore};
        use rvisor_protocol::{
            Attempt, BlobClass, BlobTag, HashAlgorithm, JobLimits, PlacementEpoch, SpawnMode,
        };

        let image_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x44; 32],
        );

        // 1. Real encoded RVBS ImageBuildSpec envelope -> true.
        let mut rvbs_payload = Vec::new();
        rvbs_payload.extend_from_slice(&IMAGE_BUILD_SPEC_MAGIC);
        rvbs_payload.extend_from_slice(&1u16.to_le_bytes());
        rvbs_payload.extend_from_slice(&[0u8; 14]);
        let rvbs_env = IndexEnvelope::new(IndexKind::Spec, vec![image_id], rvbs_payload.clone());
        let rvbs_bytes = rvbs_env.encode().expect("encode rvbs envelope");
        assert!(is_image_build_spec_envelope(&rvbs_bytes));

        // 2. Real encoded ColdBootSpec envelope ([0x03, 0x00, ...]) -> false.
        let cold_spec = ColdBootSpec {
            image: image_id,
            argv: vec!["/bin/sh".into()],
            env: vec!["PATH=/bin".into()],
            tty: false,
            options: Default::default(),
        };
        let cold_bytes = cold_spec.encode().expect("encode cold boot spec");
        assert!(!is_image_build_spec_envelope(&cold_bytes));

        // 3. Non-Spec IndexEnvelope carrying RVBS bytes in payload -> false.
        for non_spec_kind in [
            IndexKind::Manifest,
            IndexKind::ImageIndex,
            IndexKind::BuildIndex,
        ] {
            let env = IndexEnvelope::new(non_spec_kind, vec![image_id], rvbs_payload.clone());
            let encoded = env.encode().expect("encode non-spec envelope");
            assert!(
                !is_image_build_spec_envelope(&encoded),
                "non-Spec envelope {non_spec_kind:?} must not match RVBS spec guard"
            );
        }

        // 4. Corrupt / truncated / wrong-magic bytes -> false.
        assert!(!is_image_build_spec_envelope(&[]));
        assert!(!is_image_build_spec_envelope(b"RVBS"));
        assert!(!is_image_build_spec_envelope(b"BAD!garbage-envelope-bytes"));

        // 5. BlobSpecValidator rejects RVBS on ColdBoot and non-zero Manifest spec,
        //    accepts ImageBuild, ColdBootSpec, absent spec, and zero Manifest spec.
        let store = Arc::new(MemoryStore::new());
        let (rvbs_id, _) = store.put_index(&rvbs_env).expect("store rvbs");
        let (cold_id, _) = store
            .put_cold_boot_spec(&cold_spec)
            .expect("store cold boot spec");
        let validator = BlobSpecValidator::new(Arc::clone(&store) as Arc<dyn BlobStore>);

        let mk_item = |source: SpawnSource| SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x11; 16],
            job_id: JobId::new(1, 1),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source,
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
        };

        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: rvbs_id })),
            Err(RefusalReason::InvalidSpec)
        );
        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::Manifest {
                manifest: image_id,
                spec: rvbs_id,
            })),
            Err(RefusalReason::InvalidSpec)
        );
        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: cold_id })),
            Ok(())
        );
        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::Manifest {
                manifest: image_id,
                spec: BlobId::ZERO,
            })),
            Ok(())
        );
        let missing_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0xEE; 32],
        );
        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::ColdBoot { spec: missing_id })),
            Ok(())
        );
        assert_eq!(
            validator.validate_spawn(&mk_item(SpawnSource::ImageBuild { spec: rvbs_id })),
            Ok(())
        );
    }

    #[test]
    fn blob_spec_validator_fails_closed_on_non_not_found_errors_and_uses_bounded_reads() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use rvisor_blob::{BlobMeta, MemoryStore};
        use rvisor_protocol::{
            Attempt, BlobClass, BlobTag, HashAlgorithm, JobLimits, PlacementEpoch, SpawnMode,
        };

        enum ErrorMode {
            IoOnHead,
            DigestMismatchOnRange,
            BlobIdMismatchOnRange,
            OversizedRefCountHeader,
            CorruptMagicHeader,
        }

        struct FaultyStore {
            mode: ErrorMode,
            full_get_calls: AtomicUsize,
            range_bytes_requested: AtomicUsize,
        }

        impl BlobStore for FaultyStore {
            fn put(&self, _id: &BlobId, _data: &[u8]) -> Result<BlobMeta, BlobError> {
                unimplemented!()
            }

            fn get(&self, _id: &BlobId) -> Result<Vec<u8>, BlobError> {
                self.full_get_calls.fetch_add(1, Ordering::Relaxed);
                panic!("BlobSpecValidator must use bounded head + get_range, never full get()");
            }

            fn get_range(
                &self,
                id: &BlobId,
                _offset: u64,
                len: usize,
            ) -> Result<Vec<u8>, BlobError> {
                self.range_bytes_requested.fetch_add(len, Ordering::Relaxed);
                match self.mode {
                    ErrorMode::IoOnHead => unreachable!("head fails first"),
                    ErrorMode::DigestMismatchOnRange => Err(BlobError::DigestMismatch {
                        expected: id.digest,
                        actual: [0xFF; 32],
                    }),
                    ErrorMode::BlobIdMismatchOnRange => Err(BlobError::BlobIdMismatch {
                        expected: *id,
                        actual: BlobId::new(id.tag, [0xEE; 32]),
                    }),
                    ErrorMode::OversizedRefCountHeader => {
                        let mut hdr = Vec::with_capacity(ENVELOPE_HEADER_LEN);
                        hdr.extend_from_slice(&ENVELOPE_MAGIC);
                        hdr.extend_from_slice(&ENVELOPE_VERSION.to_le_bytes());
                        hdr.extend_from_slice(&(IndexKind::Spec as u16).to_le_bytes());
                        hdr.extend_from_slice(&(MAX_SPEC_ENVELOPE_REFS + 1).to_le_bytes());
                        hdr.extend_from_slice(&0u32.to_le_bytes());
                        Ok(hdr)
                    }
                    ErrorMode::CorruptMagicHeader => Ok(b"BAD!000000000000".to_vec()),
                }
            }

            fn head(&self, _id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
                match self.mode {
                    ErrorMode::IoOnHead => Err(BlobError::Io(io::Error::new(
                        ErrorKind::PermissionDenied,
                        "permission denied",
                    ))),
                    ErrorMode::OversizedRefCountHeader => Ok(Some(BlobMeta {
                        // Pretend blob is 100 MiB to ensure validator never allocates it.
                        size: 100 * 1024 * 1024,
                        last_written_unix_ms: 0,
                        version_id: None,
                    })),
                    _ => Ok(Some(BlobMeta {
                        size: 64,
                        last_written_unix_ms: 0,
                        version_id: None,
                    })),
                }
            }

            fn delete(
                &self,
                _id: &BlobId,
                _expected_version: Option<&str>,
            ) -> Result<bool, BlobError> {
                unimplemented!()
            }

            fn list(
                &self,
                _class: Option<BlobClass>,
            ) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
                unimplemented!()
            }
        }

        let spec_id = BlobId::new(
            BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            [0x55; 32],
        );
        let item = SpawnItem {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            request_id: [0x22; 16],
            job_id: JobId::new(1, 7),
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            source: SpawnSource::ColdBoot { spec: spec_id },
            mode: SpawnMode::Clone,
            runtime: JobRuntime::Rvisor,
            limits: JobLimits {
                cpu_millis: 100,
                memory_mib: 64,
            },
            deadline_unix_ms: 4_000_000_000_000,
            tenant_id: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
        };

        for mode in [
            ErrorMode::IoOnHead,
            ErrorMode::DigestMismatchOnRange,
            ErrorMode::BlobIdMismatchOnRange,
            ErrorMode::OversizedRefCountHeader,
            ErrorMode::CorruptMagicHeader,
        ] {
            let store = Arc::new(FaultyStore {
                mode,
                full_get_calls: AtomicUsize::new(0),
                range_bytes_requested: AtomicUsize::new(0),
            });
            let validator = BlobSpecValidator::new(Arc::clone(&store) as Arc<dyn BlobStore>);
            assert_eq!(
                validator.validate_spawn(&item),
                Err(RefusalReason::InvalidSpec),
                "non-NotFound error or malformed header must fail closed with InvalidSpec"
            );
            assert_eq!(store.full_get_calls.load(Ordering::Relaxed), 0);
            assert!(
                store.range_bytes_requested.load(Ordering::Relaxed) <= ENVELOPE_HEADER_LEN,
                "header inspection must stay strictly bounded"
            );
        }

        // Verify ReadOnlyLocalDirSpecValidator does not create subdirectories on a fresh dir,
        // accepts NotFound, rejects RVBS and corrupt/non-NotFound I/O errors.
        let pid = std::process::id();
        static DIR_SEQ: AtomicUsize = AtomicUsize::new(0);
        let seq = DIR_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("rvisor-ro-spec-{pid}-{seq}"));
        std::fs::create_dir_all(&root).unwrap();
        struct CleanDir(PathBuf);
        impl Drop for CleanDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _clean = CleanDir(root.clone());

        let ro = ReadOnlyLocalDirSpecValidator::new(&root);
        // 1. Missing file returns Ok(()) WITHOUT creating `d/` or `i/` subdirectories.
        assert_eq!(ro.validate_spawn(&item), Ok(()));
        assert!(!root.join("i").exists());
        assert!(!root.join("d").exists());

        // 2. A directory at the blob path triggers a non-NotFound I/O error -> fails closed.
        let blob_path = root.join(format_key(&spec_id).unwrap());
        std::fs::create_dir_all(&blob_path).unwrap();
        assert_eq!(ro.validate_spawn(&item), Err(RefusalReason::InvalidSpec));
        std::fs::remove_dir(&blob_path).unwrap();

        // 3. Truncated / corrupt blob fails closed.
        std::fs::write(&blob_path, b"short").unwrap();
        assert_eq!(ro.validate_spawn(&item), Err(RefusalReason::InvalidSpec));

        // 4. Valid RVBS envelope fails closed with InvalidSpec.
        let mem = MemoryStore::new();
        let mut rvbs_payload = Vec::from(IMAGE_BUILD_SPEC_MAGIC);
        rvbs_payload.extend_from_slice(&[1, 0, 0, 0]);
        let rvbs_env = rvisor_blob::IndexEnvelope::new(IndexKind::Spec, vec![], rvbs_payload);
        let (rvbs_id, _) = mem.put_index(&rvbs_env).unwrap();
        let rvbs_path = root.join(format_key(&rvbs_id).unwrap());
        std::fs::write(&rvbs_path, rvbs_env.encode().unwrap()).unwrap();
        let mut rvbs_item = item;
        rvbs_item.source = SpawnSource::ColdBoot { spec: rvbs_id };
        assert_eq!(
            ro.validate_spawn(&rvbs_item),
            Err(RefusalReason::InvalidSpec)
        );
    }
}

#[cfg(all(test, target_os = "linux"))]
mod gpu_scrub_tests;
