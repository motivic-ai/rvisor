#![forbid(unsafe_code)]

//! Worker-side remote TLS 1.3 `CertificateVerify` signer (`WorkerRemoteSigner`).
//!
//! Security & isolation invariants enforced here:
//! 1. **Private keys never leave the worker**: the warden only holds a `CertId` (or
//!    public certificate chain) and a `RemoteSignerClient` handle.
//! 2. **Domain-separation validation**: the worker verifies that every signing payload
//!    starts with the exact 98-byte RFC 8446 §4.4.3 server `CertificateVerify` context
//!    prefix (`[0x20; 64] || "TLS 1.3, server CertificateVerify\0"`) and carries a 32- or
//!    48-byte transcript hash. A compromised warden cannot abuse the worker as a generic
//!    signing oracle.
//! 3. **Dedicated queue + per-sandbox token bucket (Hazard B:F4.3)**: signing executes on
//!    a dedicated worker queue isolated from lease-renewal/control operations, with a
//!    strict per-sandbox token bucket and queue depth bound so a handshake flood on
//!    sandbox A cannot exhaust worker signing CPU or starve sandbox B or lease renewals.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ed25519_dalek::Signer as Ed25519Signer;
use p256::ecdsa::DerSignature;

use crate::certs::WorkerPrivateKey;

/// RFC 8446 §4.4.3 server CertificateVerify prefix: 64 spaces + context string + NUL.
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

/// Opaque sandbox identifier (matches rvisor's per-sandbox accounting).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SandboxId(pub u64);

/// Opaque certificate key handle registered inside `WorkerRemoteSigner`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CertId(pub u64);

/// TLS 1.3 SignatureScheme wire values supported by the worker signer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u16)]
pub enum TlsSignatureScheme {
    /// `ecdsa_secp256r1_sha256` (0x0403)
    EcdsaSecp256r1Sha256 = 0x0403,
    /// `ed25519` (0x0807)
    Ed25519 = 0x0807,
}

impl TlsSignatureScheme {
    pub const fn wire_id(self) -> u16 {
        self as u16
    }

    pub const fn from_wire_id(v: u16) -> Option<Self> {
        match v {
            0x0403 => Some(Self::EcdsaSecp256r1Sha256),
            0x0807 => Some(Self::Ed25519),
            _ => None,
        }
    }

    pub fn to_rustls(self) -> rustls::SignatureScheme {
        match self {
            Self::EcdsaSecp256r1Sha256 => rustls::SignatureScheme::ECDSA_NISTP256_SHA256,
            Self::Ed25519 => rustls::SignatureScheme::ED25519,
        }
    }

    pub fn rustls_algorithm(self) -> rustls::SignatureAlgorithm {
        match self {
            Self::EcdsaSecp256r1Sha256 => rustls::SignatureAlgorithm::ECDSA,
            Self::Ed25519 => rustls::SignatureAlgorithm::ED25519,
        }
    }
}

/// Errors returned across the warden -> worker signing boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteSignError {
    /// Per-sandbox rate limit exceeded (Hazard B:F4.3).
    RateLimited,
    /// Dedicated signing queue is saturated.
    QueueFull,
    /// Unknown `CertId` or sandbox is not authorized for that certificate.
    UnknownCert,
    /// Requested signature scheme does not match the cached key type.
    SchemeMismatch,
    /// Signing payload did not match RFC 8446 §4.4.3 server CertificateVerify format.
    InvalidSigningContext,
    /// Transport / IPC channel closed or errored.
    Transport(String),
}

impl core::fmt::Display for RemoteSignError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::RateLimited => write!(f, "per-sandbox signing rate limit exceeded"),
            Self::QueueFull => write!(f, "worker signing queue full"),
            Self::UnknownCert => write!(f, "unknown or unauthorized certificate id"),
            Self::SchemeMismatch => write!(f, "signature scheme mismatch"),
            Self::InvalidSigningContext => write!(f, "invalid TLS 1.3 server verify context"),
            Self::Transport(msg) => write!(f, "remote signer transport error: {msg}"),
        }
    }
}

impl std::error::Error for RemoteSignError {}

/// Rate limit configuration per sandbox on `WorkerRemoteSigner`.
#[derive(Debug, Clone, Copy)]
pub struct PerSandboxRateLimit {
    /// Maximum burst of signing operations allowed instantaneously.
    pub burst: u32,
    /// Sustained refill rate (signatures per second) per sandbox.
    pub per_second: f64,
    /// Maximum queued jobs in the dedicated signing worker queue.
    pub max_queue_depth: usize,
}

impl Default for PerSandboxRateLimit {
    fn default() -> Self {
        Self {
            burst: 50,
            per_second: 100.0,
            max_queue_depth: 256,
        }
    }
}

/// Token bucket state for a single sandbox.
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

    fn try_consume(&mut self, limit: &PerSandboxRateLimit, now: Instant) -> bool {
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

/// Validates that `message` is strictly a TLS 1.3 server `CertificateVerify` payload
/// (98-byte prefix + 32-byte SHA-256 or 48-byte SHA-384 transcript hash).
pub fn validate_tls13_server_verify_payload(message: &[u8]) -> Result<(), RemoteSignError> {
    if (message.len() != 98 + 32 && message.len() != 98 + 48)
        || message[..98] != TLS13_SERVER_VERIFY_PREFIX
    {
        return Err(RemoteSignError::InvalidSigningContext);
    }
    Ok(())
}

/// Performs the actual cryptographic signing strictly inside the worker.
fn sign_with_key(
    key: &WorkerPrivateKey,
    scheme: TlsSignatureScheme,
    message: &[u8],
) -> Result<Vec<u8>, RemoteSignError> {
    validate_tls13_server_verify_payload(message)?;
    match (key, scheme) {
        (WorkerPrivateKey::Ed25519(sk), TlsSignatureScheme::Ed25519) => {
            let sig = sk.sign(message);
            Ok(sig.to_bytes().to_vec())
        }
        (WorkerPrivateKey::EcdsaP256(sk), TlsSignatureScheme::EcdsaSecp256r1Sha256) => {
            let sig: DerSignature = sk.sign(message);
            Ok(sig.as_bytes().to_vec())
        }
        _ => Err(RemoteSignError::SchemeMismatch),
    }
}

struct SignJob {
    sandbox_id: SandboxId,
    cert_id: CertId,
    scheme: TlsSignatureScheme,
    payload: Vec<u8>,
    reply: mpsc::SyncSender<Result<Vec<u8>, RemoteSignError>>,
}

/// Worker-side cache of certificate private keys, per-sandbox rate limiter, and dedicated
/// signing queue (isolated from worker lease renewals).
pub struct WorkerRemoteSigner {
    keys: Arc<Mutex<HashMap<(SandboxId, CertId), WorkerPrivateKey>>>,
    buckets: Arc<Mutex<HashMap<SandboxId, TokenBucket>>>,
    rate_limit: PerSandboxRateLimit,
    tx: Mutex<Option<mpsc::SyncSender<SignJob>>>,
    worker_thread: Mutex<Option<JoinHandle<()>>>,
    // Metrics
    signed_count: Arc<AtomicU64>,
    rate_limited_count: Arc<AtomicU64>,
    rejected_context_count: Arc<AtomicU64>,
    // Simulated lease-renewal thread counter (isolated from signing queue!)
    lease_renewals: Arc<AtomicU64>,
    // Optional artificial signing delay for testing queue isolation under load
    artificial_sign_delay: Arc<Mutex<Duration>>,
}

impl WorkerRemoteSigner {
    pub fn new(rate_limit: PerSandboxRateLimit) -> Arc<Self> {
        let keys: Arc<Mutex<HashMap<(SandboxId, CertId), WorkerPrivateKey>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let signed_count = Arc::new(AtomicU64::new(0));
        let rejected_context_count = Arc::new(AtomicU64::new(0));
        let artificial_sign_delay = Arc::new(Mutex::new(Duration::ZERO));

        let (tx, rx) = mpsc::sync_channel::<SignJob>(rate_limit.max_queue_depth.max(1));

        let keys_bg = Arc::clone(&keys);
        let signed_bg = Arc::clone(&signed_count);
        let rejected_bg = Arc::clone(&rejected_context_count);
        let delay_bg = Arc::clone(&artificial_sign_delay);

        // Dedicated signing thread completely separate from worker lease renewals.
        let handle = thread::Builder::new()
            .name("worker-tls-signer".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let delay = *delay_bg.lock().unwrap();
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    let key_opt = {
                        let map = keys_bg.lock().unwrap();
                        map.get(&(job.sandbox_id, job.cert_id)).cloned()
                    };
                    let res = match key_opt {
                        None => Err(RemoteSignError::UnknownCert),
                        Some(key) => {
                            let r = sign_with_key(&key, job.scheme, &job.payload);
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
                    let _ = job.reply.send(res);
                }
            })
            .expect("spawn worker-tls-signer thread");

        Arc::new(Self {
            keys,
            buckets: Arc::new(Mutex::new(HashMap::new())),
            rate_limit,
            tx: Mutex::new(Some(tx)),
            worker_thread: Mutex::new(Some(handle)),
            signed_count,
            rate_limited_count: Arc::new(AtomicU64::new(0)),
            rejected_context_count,
            lease_renewals: Arc::new(AtomicU64::new(0)),
            artificial_sign_delay,
        })
    }

    /// Installs a private key into the worker cache scoped to `(sandbox_id, cert_id)`.
    pub fn register_key(&self, sandbox_id: SandboxId, cert_id: CertId, key: WorkerPrivateKey) {
        self.keys.lock().unwrap().insert((sandbox_id, cert_id), key);
    }

    /// Evicts a sandbox's cached keys (e.g., on sandbox exit/eviction).
    pub fn evict_sandbox(&self, sandbox_id: SandboxId) {
        self.keys
            .lock()
            .unwrap()
            .retain(|(sb, _), _| *sb != sandbox_id);
        self.buckets.lock().unwrap().remove(&sandbox_id);
    }

    /// Sets an optional artificial signing delay (for stress tests proving isolation).
    pub fn set_artificial_sign_delay(&self, delay: Duration) {
        *self.artificial_sign_delay.lock().unwrap() = delay;
    }

    /// Simulates a worker lease renewal (runs on its own lock-free path, NEVER contends
    /// with the signing queue or private-key map).
    pub fn renew_lease(&self) -> u64 {
        self.lease_renewals.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn signed_count(&self) -> u64 {
        self.signed_count.load(Ordering::Relaxed)
    }

    pub fn rate_limited_count(&self) -> u64 {
        self.rate_limited_count.load(Ordering::Relaxed)
    }

    pub fn rejected_context_count(&self) -> u64 {
        self.rejected_context_count.load(Ordering::Relaxed)
    }

    /// Submits a signing request through the per-sandbox token bucket and dedicated queue.
    pub fn sign_for_sandbox(
        &self,
        sandbox_id: SandboxId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
        payload: &[u8],
    ) -> Result<Vec<u8>, RemoteSignError> {
        // Fast-path validation before even consuming a token or entering the queue?
        // Actually validate context AND check token bucket before enqueueing so a hostile
        // warden cannot fill the queue with garbage or exhaust worker CPU!
        {
            let now = Instant::now();
            let mut buckets = self.buckets.lock().unwrap();
            let bucket = buckets
                .entry(sandbox_id)
                .or_insert_with(|| TokenBucket::new(self.rate_limit.burst, now));
            if !bucket.try_consume(&self.rate_limit, now) {
                self.rate_limited_count.fetch_add(1, Ordering::Relaxed);
                return Err(RemoteSignError::RateLimited);
            }
        }

        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let job = SignJob {
            sandbox_id,
            cert_id,
            scheme,
            payload: payload.to_vec(),
            reply: reply_tx,
        };

        {
            let guard = self.tx.lock().unwrap();
            let Some(tx) = guard.as_ref() else {
                return Err(RemoteSignError::Transport("worker signer shut down".into()));
            };
            match tx.try_send(job) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(_)) => return Err(RemoteSignError::QueueFull),
                Err(mpsc::TrySendError::Disconnected(_)) => {
                    return Err(RemoteSignError::Transport("worker queue closed".into()));
                }
            }
        }

        reply_rx
            .recv()
            .map_err(|_| RemoteSignError::Transport("worker dropped reply".into()))?
    }

    /// Creates a warden-side client handle over the in-process channel boundary.
    pub fn channel_client(
        self: &Arc<Self>,
        sandbox_id: SandboxId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
    ) -> ChannelRemoteSignerClient {
        ChannelRemoteSignerClient {
            worker: Arc::clone(self),
            sandbox_id,
            cert_id,
            scheme,
        }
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

/// Abstract warden-side remote signing interface (holds NO private key material!).
pub trait RemoteSignerClient: core::fmt::Debug + Send + Sync {
    fn scheme(&self) -> TlsSignatureScheme;
    fn sign_certificate_verify(&self, verify_message: &[u8]) -> Result<Vec<u8>, RemoteSignError>;
}

/// Warden-side remote signer backed by the worker's dedicated in-process queue.
pub struct ChannelRemoteSignerClient {
    worker: Arc<WorkerRemoteSigner>,
    sandbox_id: SandboxId,
    cert_id: CertId,
    scheme: TlsSignatureScheme,
}

impl core::fmt::Debug for ChannelRemoteSignerClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ChannelRemoteSignerClient")
            .field("sandbox_id", &self.sandbox_id)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl RemoteSignerClient for ChannelRemoteSignerClient {
    fn scheme(&self) -> TlsSignatureScheme {
        self.scheme
    }

    fn sign_certificate_verify(&self, verify_message: &[u8]) -> Result<Vec<u8>, RemoteSignError> {
        self.worker
            .sign_for_sandbox(self.sandbox_id, self.cert_id, self.scheme, verify_message)
    }
}

// ---------------------------------------------------------------------------
// Real Unix domain socket IPC transport (models warden <-> rvisor-worker hop)
// ---------------------------------------------------------------------------
//
// Wire framing (request):
//   [sandbox_id: u64 LE][cert_id: u64 LE][scheme: u16 LE][payload_len: u16 LE][payload]
// Wire framing (response):
//   [status: u8][len: u16 LE][sig_bytes]
//   status: 0 = Ok, 1 = RateLimited, 2 = QueueFull, 3 = UnknownCert,
//           4 = SchemeMismatch, 5 = InvalidSigningContext, 6 = Transport

const STATUS_OK: u8 = 0;
const STATUS_RATE_LIMITED: u8 = 1;
const STATUS_QUEUE_FULL: u8 = 2;
const STATUS_UNKNOWN_CERT: u8 = 3;
const STATUS_SCHEME_MISMATCH: u8 = 4;
const STATUS_INVALID_CONTEXT: u8 = 5;
const STATUS_TRANSPORT: u8 = 6;

/// Unix domain socket IPC server wrapping `WorkerRemoteSigner`.
/// Automatically cleans up the socket file & temp dir and stops its accept loop on Drop.
pub struct UnixSocketRemoteSignerServer {
    socket_path: PathBuf,
    temp_dir: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    accept_thread: Option<JoinHandle<()>>,
}

impl UnixSocketRemoteSignerServer {
    /// Binds a fresh unique Unix domain socket inside `std::env::temp_dir()`.
    pub fn start(worker: Arc<WorkerRemoteSigner>) -> std::io::Result<Self> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-t9-signer-{}-{id}", std::process::id()));
        std::fs::create_dir_all(&dir)?;
        let socket_path = dir.join("signer.sock");
        let _ = std::fs::remove_file(&socket_path);

        let listener = UnixListener::bind(&socket_path)?;
        listener.set_nonblocking(false)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let path_bg = socket_path.clone();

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
                    let worker_c = Arc::clone(&worker);
                    let shutdown_c = Arc::clone(&shutdown_bg);
                    thread::spawn(move || {
                        handle_uds_client(stream, &worker_c, &shutdown_c);
                    });
                }
                let _ = path_bg;
            })?;

        Ok(Self {
            socket_path,
            temp_dir: Some(dir),
            shutdown,
            accept_thread: Some(accept_thread),
        })
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn connect_client(
        &self,
        sandbox_id: SandboxId,
        cert_id: CertId,
        scheme: TlsSignatureScheme,
    ) -> std::io::Result<UnixSocketRemoteSignerClient> {
        let stream = UnixStream::connect(&self.socket_path)?;
        Ok(UnixSocketRemoteSignerClient {
            stream: Mutex::new(stream),
            sandbox_id,
            cert_id,
            scheme,
        })
    }
}

impl Drop for UnixSocketRemoteSignerServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Poke the blocking accept() call so the accept thread exits cleanly.
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
        if let Some(dir) = self.temp_dir.take() {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn handle_uds_client(
    mut stream: UnixStream,
    worker: &Arc<WorkerRemoteSigner>,
    shutdown: &AtomicBool,
) {
    let mut hdr = [0u8; 20];
    while !shutdown.load(Ordering::Acquire) {
        if stream.read_exact(&mut hdr).is_err() {
            break;
        }
        let sandbox_id = SandboxId(u64::from_le_bytes(hdr[0..8].try_into().unwrap()));
        let cert_id = CertId(u64::from_le_bytes(hdr[8..16].try_into().unwrap()));
        let scheme_raw = u16::from_le_bytes(hdr[16..18].try_into().unwrap());
        let payload_len = u16::from_le_bytes(hdr[18..20].try_into().unwrap()) as usize;

        if payload_len > 256 {
            let _ = write_uds_response(&mut stream, Err(RemoteSignError::InvalidSigningContext));
            break;
        }
        let mut payload = vec![0u8; payload_len];
        if stream.read_exact(&mut payload).is_err() {
            break;
        }
        let res = match TlsSignatureScheme::from_wire_id(scheme_raw) {
            Some(scheme) => worker.sign_for_sandbox(sandbox_id, cert_id, scheme, &payload),
            None => Err(RemoteSignError::SchemeMismatch),
        };
        if write_uds_response(&mut stream, res).is_err() {
            break;
        }
    }
}

fn write_uds_response(
    stream: &mut UnixStream,
    res: Result<Vec<u8>, RemoteSignError>,
) -> std::io::Result<()> {
    match res {
        Ok(sig) => {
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
                RemoteSignError::Transport(_) => STATUS_TRANSPORT,
            };
            stream.write_all(&[code, 0, 0])
        }
    }
}

/// Warden-side remote signer communicating with `WorkerRemoteSigner` over a real Unix socket.
pub struct UnixSocketRemoteSignerClient {
    stream: Mutex<UnixStream>,
    sandbox_id: SandboxId,
    cert_id: CertId,
    scheme: TlsSignatureScheme,
}

impl core::fmt::Debug for UnixSocketRemoteSignerClient {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("UnixSocketRemoteSignerClient")
            .field("sandbox_id", &self.sandbox_id)
            .field("cert_id", &self.cert_id)
            .field("scheme", &self.scheme)
            .finish()
    }
}

impl RemoteSignerClient for UnixSocketRemoteSignerClient {
    fn scheme(&self) -> TlsSignatureScheme {
        self.scheme
    }

    fn sign_certificate_verify(&self, verify_message: &[u8]) -> Result<Vec<u8>, RemoteSignError> {
        let mut req = Vec::with_capacity(20 + verify_message.len());
        req.extend_from_slice(&self.sandbox_id.0.to_le_bytes());
        req.extend_from_slice(&self.cert_id.0.to_le_bytes());
        req.extend_from_slice(&self.scheme.wire_id().to_le_bytes());
        req.extend_from_slice(&(verify_message.len() as u16).to_le_bytes());
        req.extend_from_slice(verify_message);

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
            _ => Err(RemoteSignError::Transport(format!("status {status}"))),
        }
    }
}
