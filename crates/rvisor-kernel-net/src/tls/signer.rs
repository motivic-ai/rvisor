//! Worker-side remote TLS 1.3 `CertificateVerify` signer (`RemoteSigner` + `WorkerRemoteSigner`).
//!
//! Security and isolation invariants enforced by this module:
//! 1. **Private keys never leave the worker**: the warden holds only public
//!    certificate chains, `(JobId, CertId)` handles, and a [`RemoteSigner`]
//!    handle (in-process or over Unix domain socket IPC).
//! 2. **RFC 8446 §4.4.3 domain separation**: every signing payload MUST begin
//!    with the exact 98-byte `[0x20; 64] || b"TLS 1.3, server CertificateVerify\0"`
//!    prefix and have total length `130` (SHA-256) or `146` (SHA-384) bytes.
//!    A compromised warden cannot abuse `rvisor-worker` as an arbitrary signing
//!    oracle.
//! 3. **Dedicated signing queue + per-job token bucket (Hazard B:F4.3)**:
//!    signing runs on a dedicated worker thread isolated from control-plane
//!    operations (such as lease renewals), gated by a per-job token bucket
//!    and bounded queue depth before enqueueing so one job's handshake flood
//!    cannot starve other jobs or control operations.

use core::fmt;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::io::{ErrorKind, Read, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::atomic::{AtomicBool, AtomicUsize};

use ring::rand::SystemRandom;
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, Ed25519KeyPair, KeyPair};

use crate::addr::JobId;
use crate::tls::crypto::wipe_bytes;

/// RFC 8446 §4.4.3 server `CertificateVerify` prefix: 64 spaces + context string + NUL.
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

/// Exact byte length of a SHA-256 TLS 1.3 server `CertificateVerify` signing input (`98 + 32`).
pub const TLS13_VERIFY_PAYLOAD_LEN_SHA256: usize = 98 + 32;

/// Exact byte length of a SHA-384 TLS 1.3 server `CertificateVerify` signing input (`98 + 48`).
pub const TLS13_VERIFY_PAYLOAD_LEN_SHA384: usize = 98 + 48;

/// Opaque certificate key handle registered inside [`WorkerRemoteSigner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CertId(pub u64);

/// TLS 1.3 `SignatureScheme` wire identifiers supported by Package T9.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum TlsSignatureScheme {
    /// `ecdsa_secp256r1_sha256` (`0x0403`)
    EcdsaSecp256r1Sha256 = 0x0403,
    /// `ed25519` (`0x0807`)
    Ed25519 = 0x0807,
}

impl TlsSignatureScheme {
    /// RFC 8446 wire identifier (`0x0403` or `0x0807`).
    pub const fn wire_id(self) -> u16 {
        self as u16
    }

    /// Parses a wire `SignatureScheme` identifier.
    pub const fn from_wire_id(value: u16) -> Option<Self> {
        match value {
            0x0403 => Some(Self::EcdsaSecp256r1Sha256),
            0x0807 => Some(Self::Ed25519),
            _ => None,
        }
    }
}

/// Errors returned across the warden -> worker signing boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSignError {
    /// Per-job token bucket exceeded (Hazard B:F4.3).
    RateLimited,
    /// Dedicated signing queue is saturated.
    QueueFull,
    /// Unknown `CertId` or job is not authorized to use that certificate.
    UnknownCert,
    /// Requested signature scheme does not match the registered key type.
    SchemeMismatch,
    /// Signing payload violated RFC 8446 §4.4.3 server `CertificateVerify` format.
    InvalidSigningContext,
    /// Private key bytes could not be parsed or generated.
    InvalidKey,
    /// Underlying cryptographic signing operation failed.
    SigningFailed,
    /// IPC / transport channel closed or errored.
    Transport(String),
}

impl fmt::Display for RemoteSignError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited => write!(f, "per-job signing rate limit exceeded"),
            Self::QueueFull => write!(f, "worker signing queue full"),
            Self::UnknownCert => write!(f, "unknown or unauthorized certificate id"),
            Self::SchemeMismatch => write!(f, "signature scheme mismatch"),
            Self::InvalidSigningContext => write!(f, "invalid TLS 1.3 server verify context"),
            Self::InvalidKey => write!(f, "invalid private key material"),
            Self::SigningFailed => write!(f, "cryptographic signing failed"),
            Self::Transport(msg) => write!(f, "remote signer transport error: {msg}"),
        }
    }
}

impl std::error::Error for RemoteSignError {}

/// Abstract warden-side remote signing interface (holds NO private key material).
pub trait RemoteSigner: fmt::Debug + Send + Sync {
    /// Requests a TLS 1.3 server `CertificateVerify` signature for `(job_id, cert_id)`.
    fn sign_certificate_verify(
        &self,
        job_id: JobId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, RemoteSignError>;
}

/// Validates that `verify_payload` strictly matches RFC 8446 §4.4.3 server `CertificateVerify`
/// domain separation (`[0x20; 64] || "TLS 1.3, server CertificateVerify\0" || transcript_hash`,
/// total length `130` or `146` bytes).
pub fn validate_tls13_server_verify_payload(verify_payload: &[u8]) -> Result<(), RemoteSignError> {
    if (verify_payload.len() != TLS13_VERIFY_PAYLOAD_LEN_SHA256
        && verify_payload.len() != TLS13_VERIFY_PAYLOAD_LEN_SHA384)
        || verify_payload[..98] != TLS13_SERVER_VERIFY_PREFIX
    {
        return Err(RemoteSignError::InvalidSigningContext);
    }
    Ok(())
}

/// Private key held exclusively inside `rvisor-worker` (never exported to the warden).
pub enum WorkerPrivateKey {
    /// Ed25519 key pair backed by `ring::signature::Ed25519KeyPair`.
    Ed25519(Ed25519KeyPair),
    /// ECDSA P-256 key pair backed by `ring::signature::EcdsaKeyPair`.
    EcdsaP256(EcdsaKeyPair),
}

impl fmt::Debug for WorkerPrivateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ed25519(_) => f.write_str("WorkerPrivateKey::Ed25519([REDACTED])"),
            Self::EcdsaP256(_) => f.write_str("WorkerPrivateKey::EcdsaP256([REDACTED])"),
        }
    }
}

impl WorkerPrivateKey {
    /// Loads an Ed25519 private key from PKCS#8 DER bytes.
    pub fn from_ed25519_pkcs8(pkcs8_der: &[u8]) -> Result<Self, RemoteSignError> {
        let kp = Ed25519KeyPair::from_pkcs8(pkcs8_der)
            .or_else(|_| Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der))
            .map_err(|_| RemoteSignError::InvalidKey)?;
        Ok(Self::Ed25519(kp))
    }

    /// Loads an ECDSA P-256 private key from PKCS#8 DER bytes.
    pub fn from_ecdsa_p256_pkcs8(pkcs8_der: &[u8]) -> Result<Self, RemoteSignError> {
        let rng = SystemRandom::new();
        let kp = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8_der, &rng)
            .map_err(|_| RemoteSignError::InvalidKey)?;
        Ok(Self::EcdsaP256(kp))
    }

    /// Generates a fresh Ed25519 key pair via `ring`.
    pub fn generate_ed25519() -> Result<Self, RemoteSignError> {
        let rng = SystemRandom::new();
        let doc = Ed25519KeyPair::generate_pkcs8(&rng).map_err(|_| RemoteSignError::InvalidKey)?;
        Self::from_ed25519_pkcs8(doc.as_ref())
    }

    /// Generates a fresh ECDSA P-256 key pair via `ring`.
    pub fn generate_ecdsa_p256() -> Result<Self, RemoteSignError> {
        let rng = SystemRandom::new();
        let doc = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &rng)
            .map_err(|_| RemoteSignError::InvalidKey)?;
        Self::from_ecdsa_p256_pkcs8(doc.as_ref())
    }

    /// Signature scheme corresponding to this private key.
    pub fn scheme(&self) -> TlsSignatureScheme {
        match self {
            Self::Ed25519(_) => TlsSignatureScheme::Ed25519,
            Self::EcdsaP256(_) => TlsSignatureScheme::EcdsaSecp256r1Sha256,
        }
    }

    /// Raw public key bytes (`32` bytes for Ed25519; `65`-byte SEC1 uncompressed point for P-256).
    pub fn public_key_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(kp) => kp.public_key().as_ref(),
            Self::EcdsaP256(kp) => kp.public_key().as_ref(),
        }
    }

    /// Signs a validated TLS 1.3 `CertificateVerify` payload.
    fn sign_tls13_verify(
        &self,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, RemoteSignError> {
        validate_tls13_server_verify_payload(verify_payload)?;
        match (self, scheme) {
            (Self::Ed25519(kp), TlsSignatureScheme::Ed25519) => {
                Ok(kp.sign(verify_payload).as_ref().to_vec())
            }
            (Self::EcdsaP256(kp), TlsSignatureScheme::EcdsaSecp256r1Sha256) => {
                let rng = SystemRandom::new();
                let sig = kp
                    .sign(&rng, verify_payload)
                    .map_err(|_| RemoteSignError::SigningFailed)?;
                Ok(sig.as_ref().to_vec())
            }
            _ => Err(RemoteSignError::SchemeMismatch),
        }
    }
}

/// Per-job token-bucket rate limit and signing queue depth configuration (Hazard B:F4.3).
#[derive(Debug, Clone, Copy)]
pub struct PerJobRateLimit {
    /// Maximum instantaneous burst of signing operations per job.
    pub burst: u32,
    /// Sustained refill rate (signatures per second) per job.
    pub per_second: f64,
    /// Maximum number of pending requests in the dedicated signing worker queue.
    pub max_queue_depth: usize,
}

impl Default for PerJobRateLimit {
    fn default() -> Self {
        Self {
            burst: 50,
            per_second: 100.0,
            max_queue_depth: 256,
        }
    }
}

struct TokenBucket {
    tokens: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(burst: u32, now: Instant) -> Self {
        Self {
            tokens: f64::from(burst),
            last_refill: now,
        }
    }

    fn try_consume(&mut self, limit: &PerJobRateLimit, now: Instant) -> bool {
        let elapsed = now
            .saturating_duration_since(self.last_refill)
            .as_secs_f64();
        self.tokens = (self.tokens + elapsed * limit.per_second).min(f64::from(limit.burst));
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

struct SignJob {
    job_id: JobId,
    cert_id: CertId,
    scheme: TlsSignatureScheme,
    payload: Vec<u8>,
    reply: mpsc::SyncSender<Result<Vec<u8>, RemoteSignError>>,
}

type WorkerKeyMap = Arc<Mutex<HashMap<(JobId, CertId), Arc<WorkerPrivateKey>>>>;

/// Reference worker-side TLS 1.3 remote signer reusable directly by `rvisor-worker`.
///
/// Holds certificate private keys scoped by `(JobId, CertId)`, enforces RFC 8446 §4.4.3
/// domain separation, rate-limits each job independently via a token bucket, and executes
/// cryptographic signing on a dedicated background thread isolated from worker control loops.
pub struct WorkerRemoteSigner {
    keys: WorkerKeyMap,
    buckets: Mutex<HashMap<JobId, TokenBucket>>,
    rate_limit: PerJobRateLimit,
    tx: Mutex<Option<mpsc::SyncSender<SignJob>>>,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    signed_count: Arc<AtomicU64>,
    rate_limited_count: AtomicU64,
    rejected_context_count: Arc<AtomicU64>,
    queue_full_count: AtomicU64,
    artificial_sign_delay: Arc<Mutex<Duration>>,
}

impl fmt::Debug for WorkerRemoteSigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerRemoteSigner")
            .field("rate_limit", &self.rate_limit)
            .field("signed_count", &self.signed_count())
            .field("rate_limited_count", &self.rate_limited_count())
            .field("rejected_context_count", &self.rejected_context_count())
            .field("queue_full_count", &self.queue_full_count())
            .finish()
    }
}

impl WorkerRemoteSigner {
    /// Starts a new [`WorkerRemoteSigner`] with its dedicated signing thread.
    pub fn new(rate_limit: PerJobRateLimit) -> Arc<Self> {
        let keys: WorkerKeyMap = Arc::new(Mutex::new(HashMap::new()));
        let signed_count = Arc::new(AtomicU64::new(0));
        let rejected_context_count = Arc::new(AtomicU64::new(0));
        let artificial_sign_delay = Arc::new(Mutex::new(Duration::ZERO));

        let (tx, rx) = mpsc::sync_channel::<SignJob>(rate_limit.max_queue_depth.max(1));

        let keys_bg = Arc::clone(&keys);
        let signed_bg = Arc::clone(&signed_count);
        let rejected_bg = Arc::clone(&rejected_context_count);
        let delay_bg = Arc::clone(&artificial_sign_delay);

        let handle = thread::Builder::new()
            .name("worker-tls-signer".into())
            .spawn(move || {
                while let Ok(mut job) = rx.recv() {
                    let delay = *delay_bg.lock().unwrap();
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let key_opt = {
                        let map = keys_bg.lock().unwrap();
                        map.get(&(job.job_id, job.cert_id)).cloned()
                    };
                    let res = match key_opt {
                        None => Err(RemoteSignError::UnknownCert),
                        Some(key) => {
                            let r = key.sign_tls13_verify(job.scheme, &job.payload);
                            match &r {
                                Ok(_) => {
                                    signed_bg.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(RemoteSignError::InvalidSigningContext) => {
                                    rejected_bg.fetch_add(1, Ordering::Relaxed);
                                }
                                Err(_) => {}
                            }
                            r
                        }
                    };
                    wipe_bytes(&mut job.payload);
                    let _ = job.reply.send(res);
                }
            })
            .expect("spawn worker-tls-signer thread");

        Arc::new(Self {
            keys,
            buckets: Mutex::new(HashMap::new()),
            rate_limit,
            tx: Mutex::new(Some(tx)),
            worker_thread: Mutex::new(Some(handle)),
            signed_count,
            rate_limited_count: AtomicU64::new(0),
            rejected_context_count,
            queue_full_count: AtomicU64::new(0),
            artificial_sign_delay,
        })
    }

    /// Registers a private key scoped strictly to `(job_id, cert_id)`.
    pub fn register_key(&self, job_id: JobId, cert_id: CertId, key: WorkerPrivateKey) {
        self.keys
            .lock()
            .unwrap()
            .insert((job_id, cert_id), Arc::new(key));
    }

    /// Evicts all cached keys and rate-limit state for `job_id` (e.g. on job exit/eviction).
    pub fn evict_job(&self, job_id: JobId) {
        self.keys
            .lock()
            .unwrap()
            .retain(|(jid, _), _| *jid != job_id);
        self.buckets.lock().unwrap().remove(&job_id);
    }

    /// Sets an optional artificial signing delay (intended for isolation stress tests).
    pub fn set_artificial_sign_delay(&self, delay: Duration) {
        *self.artificial_sign_delay.lock().unwrap() = delay;
    }

    /// Total successful `CertificateVerify` signatures produced.
    pub fn signed_count(&self) -> u64 {
        self.signed_count.load(Ordering::Relaxed)
    }

    /// Total requests rejected by per-job rate limiting.
    pub fn rate_limited_count(&self) -> u64 {
        self.rate_limited_count.load(Ordering::Relaxed)
    }

    /// Total requests rejected for violating RFC 8446 §4.4.3 domain separation.
    pub fn rejected_context_count(&self) -> u64 {
        self.rejected_context_count.load(Ordering::Relaxed)
    }

    /// Total requests rejected because the dedicated signing queue was full.
    pub fn queue_full_count(&self) -> u64 {
        self.queue_full_count.load(Ordering::Relaxed)
    }
}

impl RemoteSigner for WorkerRemoteSigner {
    fn sign_certificate_verify(
        &self,
        job_id: JobId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, RemoteSignError> {
        // 1. Per-job token bucket check before touching the shared signing queue (Hazard B:F4.3).
        {
            let now = Instant::now();
            let mut buckets = self.buckets.lock().unwrap();
            let bucket = buckets
                .entry(job_id)
                .or_insert_with(|| TokenBucket::new(self.rate_limit.burst, now));
            if !bucket.try_consume(&self.rate_limit, now) {
                self.rate_limited_count.fetch_add(1, Ordering::Relaxed);
                return Err(RemoteSignError::RateLimited);
            }
        }

        // 2. Fast-path domain-separation check before enqueueing so hostile payloads never
        //    consume signing-queue slots (also re-checked inside WorkerPrivateKey::sign_tls13_verify).
        if let Err(err) = validate_tls13_server_verify_payload(verify_payload) {
            self.rejected_context_count.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }

        // 3. Submit to dedicated signing thread.
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let job = SignJob {
            job_id,
            cert_id,
            scheme,
            payload: verify_payload.to_vec(),
            reply: reply_tx,
        };

        {
            let guard = self.tx.lock().unwrap();
            let Some(tx) = guard.as_ref() else {
                return Err(RemoteSignError::Transport("worker signer shut down".into()));
            };
            match tx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => {
                    self.queue_full_count.fetch_add(1, Ordering::Relaxed);
                    return Err(RemoteSignError::QueueFull);
                }
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(RemoteSignError::Transport("worker queue closed".into()));
                }
            }
        }

        reply_rx
            .recv()
            .map_err(|_| RemoteSignError::Transport("worker dropped reply".into()))?
    }
}

impl Drop for WorkerRemoteSigner {
    fn drop(&mut self) {
        let _ = self.tx.lock().unwrap().take();
        if let Some(handle) = self.worker_thread.lock().unwrap().take() {
            let _ = handle.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Unix domain socket IPC transport (warden <-> rvisor-worker signing boundary)
// ---------------------------------------------------------------------------
//
// Request wire framing (22-byte header + payload):
//   [job_id: 10 bytes LE][cert_id: u64 LE (8)][scheme: u16 LE (2)][payload_len: u16 LE (2)][payload]
//
// Response wire framing (3-byte header + signature):
//   [status: u8][sig_len: u16 LE][sig_bytes]

#[cfg(unix)]
const UDS_REQ_HDR_LEN: usize = 22;
#[cfg(unix)]
const UDS_MAX_REQ_PAYLOAD: usize = 256;
#[cfg(unix)]
const UDS_MAX_RESP_SIG: usize = 512;

#[cfg(unix)]
const STATUS_OK: u8 = 0;
#[cfg(unix)]
const STATUS_RATE_LIMITED: u8 = 1;
#[cfg(unix)]
const STATUS_QUEUE_FULL: u8 = 2;
#[cfg(unix)]
const STATUS_UNKNOWN_CERT: u8 = 3;
#[cfg(unix)]
const STATUS_SCHEME_MISMATCH: u8 = 4;
#[cfg(unix)]
const STATUS_INVALID_CONTEXT: u8 = 5;
#[cfg(unix)]
const STATUS_SIGNING_FAILED: u8 = 6;
#[cfg(unix)]
const STATUS_TRANSPORT: u8 = 7;

/// Maximum concurrent client handler threads spawned by [`UnixSocketRemoteSignerServer`].
#[cfg(unix)]
pub const MAX_SIGNER_CONNS: usize = 64;

#[cfg(unix)]
struct ConnPermit(Arc<AtomicUsize>);

#[cfg(unix)]
impl Drop for ConnPermit {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Unix domain socket IPC server wrapping [`WorkerRemoteSigner`].
///
/// Cleans up its socket file (and temporary directory if created via
/// [`Self::start_in_temp_dir`]) and joins its background threads on [`Drop`].
#[cfg(unix)]
pub struct UnixSocketRemoteSignerServer {
    socket_path: PathBuf,
    temp_dir: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
    client_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

#[cfg(unix)]
impl fmt::Debug for UnixSocketRemoteSignerServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixSocketRemoteSignerServer")
            .field("socket_path", &self.socket_path)
            .finish()
    }
}

#[cfg(unix)]
impl UnixSocketRemoteSignerServer {
    /// Binds a Unix domain socket at `socket_path` serving `worker`.
    ///
    /// If `pinned_job_id` is `Some(expected)`, any request whose wire `job_id`
    /// differs from `expected` is rejected with [`RemoteSignError::UnknownCert`],
    /// enforcing per-warden authentication on a per-job socket.
    pub fn bind(
        socket_path: impl AsRef<Path>,
        worker: Arc<WorkerRemoteSigner>,
        pinned_job_id: Option<JobId>,
    ) -> std::io::Result<Self> {
        Self::bind_inner(
            socket_path.as_ref().to_path_buf(),
            None,
            worker,
            pinned_job_id,
        )
    }

    /// Binds a fresh Unix domain socket inside a unique per-process temporary directory
    /// under `std::env::temp_dir()`. Safe for shared machines; directory and socket are
    /// removed automatically on [`Drop`].
    pub fn start_in_temp_dir(worker: Arc<WorkerRemoteSigner>) -> std::io::Result<Self> {
        Self::start_in_temp_dir_with_pin(worker, None)
    }

    /// Like [`Self::start_in_temp_dir`], additionally pinning all requests on this socket
    /// to a single [`JobId`].
    pub fn start_in_temp_dir_for_job(
        worker: Arc<WorkerRemoteSigner>,
        pinned_job_id: JobId,
    ) -> std::io::Result<Self> {
        Self::start_in_temp_dir_with_pin(worker, Some(pinned_job_id))
    }

    fn start_in_temp_dir_with_pin(
        worker: Arc<WorkerRemoteSigner>,
        pinned_job_id: Option<JobId>,
    ) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-tls-signer-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let socket_path = dir.join("signer.sock");
        match Self::bind_inner(socket_path, Some(dir.clone()), worker, pinned_job_id) {
            Ok(server) => Ok(server),
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(err)
            }
        }
    }

    fn bind_inner(
        socket_path: PathBuf,
        temp_dir: Option<PathBuf>,
        worker: Arc<WorkerRemoteSigner>,
        pinned_job_id: Option<JobId>,
    ) -> std::io::Result<Self> {
        let _ = std::fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(false)?;

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let client_threads = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
        let client_threads_bg = Arc::clone(&client_threads);
        let active_conns = Arc::new(AtomicUsize::new(0));
        let active_conns_bg = Arc::clone(&active_conns);

        let accept_thread = thread::Builder::new()
            .name("worker-signer-uds".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if shutdown_bg.load(Ordering::Acquire) {
                        break;
                    }
                    let Ok(stream) = incoming else {
                        if shutdown_bg.load(Ordering::Acquire) {
                            break;
                        }
                        continue;
                    };
                    // Prune finished client JoinHandles before spawning a new thread.
                    {
                        let mut guard = client_threads_bg.lock().unwrap();
                        let mut i = 0;
                        while i < guard.len() {
                            if guard[i].is_finished() {
                                let done = guard.swap_remove(i);
                                let _ = done.join();
                            } else {
                                i += 1;
                            }
                        }
                    }
                    // Enforce concurrent handler cap via atomic permit counter.
                    let acquired = active_conns_bg
                        .try_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                            (cur < MAX_SIGNER_CONNS).then_some(cur + 1)
                        })
                        .is_ok();
                    if !acquired {
                        drop(stream);
                        continue;
                    }
                    let permit = ConnPermit(Arc::clone(&active_conns_bg));
                    let worker_c = Arc::clone(&worker);
                    let shutdown_c = Arc::clone(&shutdown_bg);
                    if let Ok(handle) = thread::Builder::new()
                        .name("worker-signer-uds-conn".into())
                        .spawn(move || {
                            let _permit = permit;
                            handle_uds_client(stream, &worker_c, pinned_job_id, &shutdown_c);
                        })
                    {
                        client_threads_bg.lock().unwrap().push(handle);
                    }
                }
            })?;

        Ok(Self {
            socket_path,
            temp_dir,
            shutdown,
            accept_thread: Some(accept_thread),
            client_threads,
        })
    }

    /// Filesystem path of the bound Unix domain socket.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Opens a connected [`UnixSocketRemoteSignerClient`] to this server.
    pub fn connect_client(&self) -> std::io::Result<UnixSocketRemoteSignerClient> {
        UnixSocketRemoteSignerClient::connect(&self.socket_path)
    }
}

#[cfg(unix)]
impl Drop for UnixSocketRemoteSignerServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Unblock listener.incoming() cleanly.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let handles = core::mem::take(&mut *self.client_threads.lock().unwrap());
        for handle in handles {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        if let Some(dir) = self.temp_dir.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(unix)]
fn read_exact_interruptible(
    stream: &mut UnixStream,
    buf: &mut [u8],
    shutdown: &AtomicBool,
) -> std::io::Result<bool> {
    let mut off = 0;
    while off < buf.len() {
        if shutdown.load(Ordering::Acquire) {
            return Ok(false);
        }
        match stream.read(&mut buf[off..]) {
            Ok(0) => return Ok(false),
            Ok(n) => off += n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                // Only keep polling on idle boundaries or short in-flight stalls; re-check shutdown.
                continue;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(true)
}

#[cfg(unix)]
fn handle_uds_client(
    mut stream: UnixStream,
    worker: &Arc<WorkerRemoteSigner>,
    pinned_job_id: Option<JobId>,
    shutdown: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(25)));
    let mut hdr = [0u8; UDS_REQ_HDR_LEN];
    while let Ok(true) = read_exact_interruptible(&mut stream, &mut hdr, shutdown) {
        let job_id_bytes: [u8; 10] = hdr[0..10].try_into().unwrap();
        let job_id = JobId::from_le_bytes(job_id_bytes);
        let cert_id = CertId(u64::from_le_bytes(hdr[10..18].try_into().unwrap()));
        let scheme_raw = u16::from_le_bytes(hdr[18..20].try_into().unwrap());
        let payload_len = u16::from_le_bytes(hdr[20..22].try_into().unwrap()) as usize;

        if payload_len > UDS_MAX_REQ_PAYLOAD {
            let _ = write_uds_response(&mut stream, Err(RemoteSignError::InvalidSigningContext));
            break;
        }
        let mut payload = vec![0u8; payload_len];
        match read_exact_interruptible(&mut stream, &mut payload, shutdown) {
            Ok(true) => {}
            Ok(false) | Err(_) => break,
        }

        let res = if pinned_job_id.is_some_and(|expected| expected != job_id) {
            Err(RemoteSignError::UnknownCert)
        } else {
            match TlsSignatureScheme::from_wire_id(scheme_raw) {
                Some(scheme) => worker.sign_certificate_verify(job_id, cert_id, scheme, &payload),
                None => Err(RemoteSignError::SchemeMismatch),
            }
        };
        wipe_bytes(&mut payload);

        if write_uds_response(&mut stream, res).is_err() {
            break;
        }
    }
}

#[cfg(unix)]
fn write_uds_response(
    stream: &mut UnixStream,
    res: Result<Vec<u8>, RemoteSignError>,
) -> std::io::Result<()> {
    match res {
        Ok(sig) => {
            if sig.len() > UDS_MAX_RESP_SIG {
                return stream.write_all(&[STATUS_SIGNING_FAILED, 0, 0]);
            }
            let mut resp = Vec::with_capacity(3 + sig.len());
            resp.push(STATUS_OK);
            resp.extend_from_slice(&(sig.len() as u16).to_le_bytes());
            resp.extend_from_slice(&sig);
            stream.write_all(&resp)
        }
        Err(err) => {
            let code = match err {
                RemoteSignError::RateLimited => STATUS_RATE_LIMITED,
                RemoteSignError::QueueFull => STATUS_QUEUE_FULL,
                RemoteSignError::UnknownCert => STATUS_UNKNOWN_CERT,
                RemoteSignError::SchemeMismatch => STATUS_SCHEME_MISMATCH,
                RemoteSignError::InvalidSigningContext => STATUS_INVALID_CONTEXT,
                RemoteSignError::InvalidKey | RemoteSignError::SigningFailed => {
                    STATUS_SIGNING_FAILED
                }
                RemoteSignError::Transport(_) => STATUS_TRANSPORT,
            };
            stream.write_all(&[code, 0, 0])
        }
    }
}

/// Warden-side [`RemoteSigner`] client communicating with [`UnixSocketRemoteSignerServer`]
/// over a Unix domain socket.
#[cfg(unix)]
pub struct UnixSocketRemoteSignerClient {
    stream: Mutex<UnixStream>,
    socket_path: PathBuf,
}

#[cfg(unix)]
impl fmt::Debug for UnixSocketRemoteSignerClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UnixSocketRemoteSignerClient")
            .field("socket_path", &self.socket_path)
            .finish()
    }
}

#[cfg(unix)]
impl UnixSocketRemoteSignerClient {
    /// Connects to a bound [`UnixSocketRemoteSignerServer`] socket.
    pub fn connect(socket_path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = socket_path.as_ref().to_path_buf();
        let stream = UnixStream::connect(&path)?;
        Ok(Self {
            stream: Mutex::new(stream),
            socket_path: path,
        })
    }
}

#[cfg(unix)]
impl RemoteSigner for UnixSocketRemoteSignerClient {
    fn sign_certificate_verify(
        &self,
        job_id: JobId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
        verify_payload: &[u8],
    ) -> Result<Vec<u8>, RemoteSignError> {
        if verify_payload.len() > UDS_MAX_REQ_PAYLOAD {
            return Err(RemoteSignError::InvalidSigningContext);
        }
        let mut req = Vec::with_capacity(UDS_REQ_HDR_LEN + verify_payload.len());
        req.extend_from_slice(&job_id.to_le_bytes());
        req.extend_from_slice(&cert_id.0.to_le_bytes());
        req.extend_from_slice(&scheme.wire_id().to_le_bytes());
        req.extend_from_slice(&(verify_payload.len() as u16).to_le_bytes());
        req.extend_from_slice(verify_payload);

        let mut stream = self.stream.lock().unwrap();
        stream
            .write_all(&req)
            .map_err(|e| RemoteSignError::Transport(e.to_string()))?;

        let mut resp_hdr = [0u8; 3];
        stream
            .read_exact(&mut resp_hdr)
            .map_err(|e| RemoteSignError::Transport(e.to_string()))?;

        let status = resp_hdr[0];
        let sig_len = u16::from_le_bytes([resp_hdr[1], resp_hdr[2]]) as usize;
        match status {
            STATUS_OK => {
                if sig_len > UDS_MAX_RESP_SIG {
                    return Err(RemoteSignError::Transport("signature too large".into()));
                }
                let mut sig = vec![0u8; sig_len];
                stream
                    .read_exact(&mut sig)
                    .map_err(|e| RemoteSignError::Transport(e.to_string()))?;
                Ok(sig)
            }
            STATUS_RATE_LIMITED => Err(RemoteSignError::RateLimited),
            STATUS_QUEUE_FULL => Err(RemoteSignError::QueueFull),
            STATUS_UNKNOWN_CERT => Err(RemoteSignError::UnknownCert),
            STATUS_SCHEME_MISMATCH => Err(RemoteSignError::SchemeMismatch),
            STATUS_INVALID_CONTEXT => Err(RemoteSignError::InvalidSigningContext),
            STATUS_SIGNING_FAILED => Err(RemoteSignError::SigningFailed),
            _ => Err(RemoteSignError::Transport(format!("status {status}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ring::signature::{ECDSA_P256_SHA256_ASN1, ED25519, UnparsedPublicKey};

    #[test]
    fn domain_separation_enforced_strictly() {
        let mut valid_256 = TLS13_SERVER_VERIFY_PREFIX.to_vec();
        valid_256.extend_from_slice(&[0x11; 32]);
        assert_eq!(validate_tls13_server_verify_payload(&valid_256), Ok(()));

        let mut valid_384 = TLS13_SERVER_VERIFY_PREFIX.to_vec();
        valid_384.extend_from_slice(&[0x22; 48]);
        assert_eq!(validate_tls13_server_verify_payload(&valid_384), Ok(()));

        // Wrong length
        assert_eq!(
            validate_tls13_server_verify_payload(&valid_256[..129]),
            Err(RemoteSignError::InvalidSigningContext)
        );
        // Client CertificateVerify prefix must be rejected by server signer!
        let mut client_ctx = [0x20u8; 98];
        let ctx = b"TLS 1.3, client CertificateVerify\x00";
        client_ctx[64..64 + ctx.len()].copy_from_slice(ctx);
        let mut bad = client_ctx.to_vec();
        bad.extend_from_slice(&[0x11; 32]);
        assert_eq!(
            validate_tls13_server_verify_payload(&bad),
            Err(RemoteSignError::InvalidSigningContext)
        );
    }

    #[test]
    fn worker_signer_verifies_ed25519_and_p256_signatures() {
        let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
        let ed = WorkerPrivateKey::generate_ed25519().unwrap();
        let ed_pub = ed.public_key_bytes().to_vec();
        let p256 = WorkerPrivateKey::generate_ecdsa_p256().unwrap();
        let p256_pub = p256.public_key_bytes().to_vec();

        let job = JobId::new(1, 7);
        worker.register_key(job, CertId(1), ed);
        worker.register_key(job, CertId(2), p256);

        let mut payload = TLS13_SERVER_VERIFY_PREFIX.to_vec();
        payload.extend_from_slice(&[0xAB; 32]);

        let ed_sig = worker
            .sign_certificate_verify(job, CertId(1), TlsSignatureScheme::Ed25519, &payload)
            .unwrap();
        UnparsedPublicKey::new(&ED25519, &ed_pub)
            .verify(&payload, &ed_sig)
            .unwrap();

        let p256_sig = worker
            .sign_certificate_verify(
                job,
                CertId(2),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
                &payload,
            )
            .unwrap();
        UnparsedPublicKey::new(&ECDSA_P256_SHA256_ASN1, &p256_pub)
            .verify(&payload, &p256_sig)
            .unwrap();

        // Scheme mismatch rejected
        assert_eq!(
            worker.sign_certificate_verify(
                job,
                CertId(1),
                TlsSignatureScheme::EcdsaSecp256r1Sha256,
                &payload
            ),
            Err(RemoteSignError::SchemeMismatch)
        );
    }

    #[cfg(unix)]
    #[test]
    fn uds_signer_server_prunes_finished_handles_and_uses_tls_temp_prefix() {
        let worker = WorkerRemoteSigner::new(PerJobRateLimit::default());
        let server = UnixSocketRemoteSignerServer::start_in_temp_dir(worker).unwrap();
        let path_str = server.socket_path().to_string_lossy();
        assert!(
            path_str.contains("rvisor-tls-signer-"),
            "unexpected temp dir prefix: {path_str}"
        );
        assert!(
            !path_str.contains("rvisor-t9-signer-"),
            "milestone jargon must not appear in temp dir prefix: {path_str}"
        );

        // Open and immediately close 20 sequential connections; pruning must keep
        // retained JoinHandles well below total historical connections.
        for _ in 0..20 {
            let client = server.connect_client().unwrap();
            drop(client);
            thread::sleep(Duration::from_millis(2));
        }
        // One more connect triggers pruning of prior finished handles.
        let last = server.connect_client().unwrap();
        drop(last);
        thread::sleep(Duration::from_millis(10));
        let retained = server.client_threads.lock().unwrap().len();
        assert!(
            retained <= 4,
            "finished JoinHandles should be pruned, found {retained} retained"
        );
    }
}
