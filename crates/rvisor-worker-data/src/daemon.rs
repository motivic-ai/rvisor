//! Worker Data Relay Daemon (`WorkerDataDaemon`), lifecycle handle (`WorkerDataHandle`), and
//! CLI entry point (`run_data_relay_main`).
//!
//! Listens on a Unix domain socket (`--listen unix://<path>`), authenticates peers via
//! `SO_PEERCRED`, passes sealed `rvisor_ring::RingPair` file descriptors via `SCM_RIGHTS`, and
//! serves same-machine bounded Rings and competing multi-reader Queues completely over shared
//! memory with zero TCP/network hops (plus an optional [`UpstreamDataRelay`] hook for forwarding
//! remote data objects).

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_ring::{
    PeerCred, RingConfig, RingEndpoint, RingError, RingPair, RingPairConfig, peer_cred,
};

use crate::error::{StatusCode, WorkerDataError};
use crate::proto::{
    DEFAULT_DATA_MAX_MSG_LEN, DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_SPIN_ITERS, RequestView,
    WORKER_DATA_PROTO_VERSION, decode_request_view, default_data_ring_pair_config,
    encode_error_into, encode_hello_ack_into, encode_pong_into, encode_queue_acked_into,
    encode_queue_deliveries_into, encode_queue_nacked_into, encode_queue_opened_into,
    encode_queue_put_ack_into, encode_ring_appended_into, encode_ring_lagged_into,
    encode_ring_opened_into, encode_ring_seeked_into, encode_upstream_reply_into,
    negotiate_version,
};
use crate::shm_queue::LocalMultiReaderQueue;
use crate::shm_ring::LocalRing;

/// Socket timeout applied only during the initial Unix-socket `RingPair` `SCM_RIGHTS` handshake.
const HANDSHAKE_SOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Optional upstream forwarding hook installed on [`WorkerDataDaemon`] for remote data objects
/// (e.g. forwarding `RVDT` payloads to `rvisor-infra-data` across the cluster).
pub trait UpstreamDataRelay: Send + Sync {
    /// Forward an opaque binary payload for `object_id` on behalf of `sandbox_id`.
    fn forward(
        &self,
        sandbox_id: u64,
        object_id: u64,
        payload: &[u8],
    ) -> Result<Vec<u8>, WorkerDataError>;
}

/// Optional peer-credential predicate invoked on accepted Unix socket connections.
pub type PeerCredValidator = Arc<dyn Fn(PeerCred) -> Result<(), String> + Send + Sync>;

/// Configuration for [`WorkerDataDaemon`].
#[derive(Clone)]
pub struct WorkerDataConfig {
    /// Shared-memory ring configuration handed to connecting wardens/clients.
    pub ring_config: RingPairConfig,
    /// Default bounded entry retention for newly created local Rings when caller passes `0`.
    pub default_ring_capacity: u32,
    /// Default bounded capacity for newly created local Queues when caller passes `0`.
    pub default_queue_capacity: u32,
    /// Default visibility timeout for newly created local Queues when caller passes `0`.
    pub default_visibility_timeout: Duration,
    /// Poll interval used by session loops so shutdown/drop exits promptly without affecting
    /// active adaptive-spin RTT.
    pub session_poll_interval: Duration,
    /// Optional custom `SO_PEERCRED` check applied to Unix socket connections.
    pub peer_cred_validator: Option<PeerCredValidator>,
}

impl Default for WorkerDataConfig {
    fn default() -> Self {
        Self {
            ring_config: default_data_ring_pair_config(),
            default_ring_capacity: 65_536,
            default_queue_capacity: 65_536,
            default_visibility_timeout: Duration::from_secs(30),
            session_poll_interval: Duration::from_millis(25),
            peer_cred_validator: None,
        }
    }
}

impl fmt::Debug for WorkerDataConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerDataConfig")
            .field("ring_config", &self.ring_config)
            .field("default_ring_capacity", &self.default_ring_capacity)
            .field("default_queue_capacity", &self.default_queue_capacity)
            .field(
                "default_visibility_timeout",
                &self.default_visibility_timeout,
            )
            .field("session_poll_interval", &self.session_poll_interval)
            .field(
                "has_peer_cred_validator",
                &self.peer_cred_validator.is_some(),
            )
            .finish()
    }
}

/// Snapshot of runtime counters reported by [`WorkerDataDaemon`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct WorkerDataStats {
    pub accepted_sessions: u64,
    pub active_sessions: u64,
    pub requests_handled: u64,
    pub local_rings: usize,
    pub local_queues: usize,
}

struct ObjectCatalog {
    next_id: u64,
    rings_by_name: HashMap<String, u64>,
    rings: HashMap<u64, Arc<LocalRing>>,
    queues_by_name: HashMap<String, u64>,
    queues: HashMap<u64, Arc<LocalMultiReaderQueue>>,
}

impl ObjectCatalog {
    fn new() -> Self {
        Self {
            next_id: 1,
            rings_by_name: HashMap::new(),
            rings: HashMap::new(),
            queues_by_name: HashMap::new(),
            queues: HashMap::new(),
        }
    }
}

struct DaemonShared {
    config: WorkerDataConfig,
    catalog: RwLock<ObjectCatalog>,
    upstream: RwLock<Option<Arc<dyn UpstreamDataRelay>>>,
    accepted_sessions: AtomicU64,
    active_sessions: AtomicU64,
    requests_handled: AtomicU64,
    shutdown: AtomicBool,
}

impl DaemonShared {
    fn create_or_open_ring(
        &self,
        name: &str,
        requested_capacity: u32,
    ) -> Result<(u64, Arc<LocalRing>), WorkerDataError> {
        if name.is_empty() {
            return Err(WorkerDataError::InvalidRequest(
                "ring name must not be empty".into(),
            ));
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = cat.rings_by_name.get(name)
                && let Some(ring) = cat.rings.get(&id)
            {
                return Ok((id, Arc::clone(ring)));
            }
        }
        let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = cat.rings_by_name.get(name)
            && let Some(ring) = cat.rings.get(&id)
        {
            return Ok((id, Arc::clone(ring)));
        }
        let cap = if requested_capacity == 0 {
            self.config.default_ring_capacity
        } else {
            requested_capacity
        };
        let ring = Arc::new(LocalRing::new(cap)?);
        let id = cat.next_id;
        cat.next_id += 1;
        cat.rings_by_name.insert(name.to_owned(), id);
        cat.rings.insert(id, Arc::clone(&ring));
        Ok((id, ring))
    }

    fn get_ring(&self, ring_id: u64) -> Result<Arc<LocalRing>, WorkerDataError> {
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .rings
            .get(&ring_id)
            .cloned()
            .ok_or_else(|| WorkerDataError::NotFound(format!("ring {ring_id}")))
    }

    fn create_or_open_queue(
        &self,
        name: &str,
        requested_capacity: u32,
        default_visibility_ms: u64,
    ) -> Result<(u64, Arc<LocalMultiReaderQueue>), WorkerDataError> {
        if name.is_empty() {
            return Err(WorkerDataError::InvalidRequest(
                "queue name must not be empty".into(),
            ));
        }
        {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            if let Some(&id) = cat.queues_by_name.get(name)
                && let Some(q) = cat.queues.get(&id)
            {
                return Ok((id, Arc::clone(q)));
            }
        }
        let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
        if let Some(&id) = cat.queues_by_name.get(name)
            && let Some(q) = cat.queues.get(&id)
        {
            return Ok((id, Arc::clone(q)));
        }
        let cap = if requested_capacity == 0 {
            self.config.default_queue_capacity
        } else {
            requested_capacity
        } as usize;
        let vis = if default_visibility_ms == 0 {
            self.config.default_visibility_timeout
        } else {
            Duration::from_millis(default_visibility_ms)
        };
        let queue = Arc::new(LocalMultiReaderQueue::new(cap, vis)?);
        let id = cat.next_id;
        cat.next_id += 1;
        cat.queues_by_name.insert(name.to_owned(), id);
        cat.queues.insert(id, Arc::clone(&queue));
        Ok((id, queue))
    }

    fn get_queue(&self, queue_id: u64) -> Result<Arc<LocalMultiReaderQueue>, WorkerDataError> {
        self.catalog
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .queues
            .get(&queue_id)
            .cloned()
            .ok_or_else(|| WorkerDataError::NotFound(format!("queue {queue_id}")))
    }

    fn stats(&self) -> WorkerDataStats {
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        WorkerDataStats {
            accepted_sessions: self.accepted_sessions.load(Ordering::Relaxed),
            active_sessions: self.active_sessions.load(Ordering::Relaxed),
            requests_handled: self.requests_handled.load(Ordering::Relaxed),
            local_rings: cat.rings.len(),
            local_queues: cat.queues.len(),
        }
    }
}

/// Per-machine worker data relay daemon serving same-worker Rings and Queues over `rvisor-ring`
/// shared memory.
#[derive(Clone)]
pub struct WorkerDataDaemon {
    shared: Arc<DaemonShared>,
}

impl fmt::Debug for WorkerDataDaemon {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerDataDaemon")
            .field("config", &self.shared.config)
            .field("stats", &self.stats())
            .finish()
    }
}

impl WorkerDataDaemon {
    /// Construct a new [`WorkerDataDaemon`] with the given configuration.
    pub fn new(config: WorkerDataConfig) -> Result<Self, WorkerDataError> {
        config.ring_config.validate()?;
        Ok(Self {
            shared: Arc::new(DaemonShared {
                config,
                catalog: RwLock::new(ObjectCatalog::new()),
                upstream: RwLock::new(None),
                accepted_sessions: AtomicU64::new(0),
                active_sessions: AtomicU64::new(0),
                requests_handled: AtomicU64::new(0),
                shutdown: AtomicBool::new(false),
            }),
        })
    }

    /// Install an optional [`UpstreamDataRelay`] hook for remote objects.
    pub fn set_upstream_relay(&self, relay: Arc<dyn UpstreamDataRelay>) {
        *self
            .shared
            .upstream
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(relay);
    }

    /// Builder-style helper installing an [`UpstreamDataRelay`].
    pub fn with_upstream_relay(self, relay: Arc<dyn UpstreamDataRelay>) -> Self {
        self.set_upstream_relay(relay);
        self
    }

    /// Bind a Unix domain socket at `socket_path` and start serving client/warden handshakes,
    /// returning an RAII [`WorkerDataHandle`] that cleanly stops and joins all threads on `Drop`.
    pub fn start_unix(
        &self,
        socket_path: impl AsRef<Path>,
    ) -> Result<WorkerDataHandle, WorkerDataError> {
        let path = socket_path.as_ref().to_path_buf();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(WorkerDataError::Io(e)),
        }

        let listener = UnixListener::bind(&path)?;
        let shared = Arc::clone(&self.shared);
        let sessions = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
        let sessions_accept = Arc::clone(&sessions);
        let listener_thread = thread::Builder::new()
            .name("worker-data-accept".into())
            .spawn(move || accept_unix_loop(listener, shared, sessions_accept))?;

        Ok(WorkerDataHandle {
            daemon: self.clone(),
            socket_path: Mutex::new(Some(path)),
            listener_thread: Mutex::new(Some(listener_thread)),
            session_threads: sessions,
        })
    }

    /// Start an in-process handle (without binding a Unix socket) that can accept directly attached
    /// [`RingEndpoint`]s and joins all session threads cleanly on `Drop`.
    pub fn start_in_process(&self) -> WorkerDataHandle {
        WorkerDataHandle {
            daemon: self.clone(),
            socket_path: Mutex::new(None),
            listener_thread: Mutex::new(None),
            session_threads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Return current daemon statistics.
    pub fn stats(&self) -> WorkerDataStats {
        self.shared.stats()
    }

    /// Look up a local ring by name (useful for worker-side inspection or tests).
    pub fn ring_by_name(&self, name: &str) -> Option<Arc<LocalRing>> {
        let cat = self
            .shared
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let &id = cat.rings_by_name.get(name)?;
        cat.rings.get(&id).cloned()
    }

    /// Look up a local multi-reader queue by name.
    pub fn queue_by_name(&self, name: &str) -> Option<Arc<LocalMultiReaderQueue>> {
        let cat = self
            .shared
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let &id = cat.queues_by_name.get(name)?;
        cat.queues.get(&id).cloned()
    }
}

/// RAII handle to a running [`WorkerDataDaemon`].
///
/// Stops the accept listener, signals all session threads to exit, removes the bound Unix socket
/// file, and joins every spawned thread cleanly on [`Drop`].
pub struct WorkerDataHandle {
    daemon: WorkerDataDaemon,
    socket_path: Mutex<Option<PathBuf>>,
    listener_thread: Mutex<Option<JoinHandle<()>>>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl fmt::Debug for WorkerDataHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sock = self
            .socket_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        f.debug_struct("WorkerDataHandle")
            .field("socket_path", &sock)
            .field("stats", &self.daemon.stats())
            .finish()
    }
}

impl WorkerDataHandle {
    /// Access the underlying [`WorkerDataDaemon`].
    pub fn daemon(&self) -> &WorkerDataDaemon {
        &self.daemon
    }

    /// Bound Unix domain socket path, if started via [`WorkerDataDaemon::start_unix`].
    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Attach a pre-established [`RingEndpoint`] (e.g. from [`RingPair::create`]) directly to this
    /// running daemon on a tracked session thread.
    pub fn attach_endpoint(&self, endpoint: RingEndpoint) -> Result<(), WorkerDataError> {
        let shared = Arc::clone(&self.daemon.shared);
        if shared.shutdown.load(Ordering::Acquire) {
            return Err(WorkerDataError::Closed);
        }
        let handle = thread::Builder::new()
            .name("worker-data-sess".into())
            .spawn(move || serve_session(shared, endpoint))?;
        push_session_handle(&self.session_threads, handle);
        Ok(())
    }

    /// Return current daemon statistics.
    pub fn stats(&self) -> WorkerDataStats {
        self.daemon.stats()
    }

    /// Stop the listener and all active sessions cleanly, joining every thread. Idempotent.
    pub fn shutdown(&self) {
        self.daemon.shared.shutdown.store(true, Ordering::SeqCst);

        let sock_path = self
            .socket_path
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(path) = &sock_path {
            // Unblock `listener.incoming()` promptly.
            let _ = UnixStream::connect(path);
        }

        if let Some(handle) = self
            .listener_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }

        if let Some(path) = sock_path {
            let _ = fs::remove_file(path);
        }

        let handles = std::mem::take(
            &mut *self
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        for h in handles {
            let _ = h.join();
        }
    }
}

impl Drop for WorkerDataHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn push_session_handle(threads: &Mutex<Vec<JoinHandle<()>>>, handle: JoinHandle<()>) {
    let mut guard = threads.lock().unwrap_or_else(|e| e.into_inner());
    let mut i = 0;
    while i < guard.len() {
        if guard[i].is_finished() {
            let finished = guard.swap_remove(i);
            let _ = finished.join();
        } else {
            i += 1;
        }
    }
    guard.push(handle);
}

fn accept_unix_loop(
    listener: UnixListener,
    shared: Arc<DaemonShared>,
    sessions: Arc<Mutex<Vec<JoinHandle<()>>>>,
) {
    for incoming in listener.incoming() {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        let Ok(stream) = incoming else {
            if shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            continue;
        };
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }

        let conn_shared = Arc::clone(&shared);
        if let Ok(handle) = thread::Builder::new()
            .name("worker-data-unix-sess".into())
            .spawn(move || {
                let _ = stream.set_read_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));
                let _ = stream.set_write_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));

                // Authenticate connecting peer credentials via `SO_PEERCRED` before allocating
                // shared-memory rings.
                let Ok(cred) = peer_cred(&stream) else {
                    return;
                };
                if let Some(validator) = &conn_shared.config.peer_cred_validator
                    && validator(cred).is_err()
                {
                    return;
                }

                // Daemon creates the sealed `RingPair` with daemon-enforced size quotas and passes
                // the client half's 6 fds over `SCM_RIGHTS`.
                let Ok(endpoint) = RingPair::send_to_peer(&stream, conn_shared.config.ring_config)
                else {
                    return;
                };
                let _ = stream.set_read_timeout(None);
                let _ = stream.set_write_timeout(None);
                serve_session(conn_shared, endpoint);
            })
        {
            push_session_handle(&sessions, handle);
        }
    }
}

struct ActiveSessionGuard {
    shared: Arc<DaemonShared>,
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        self.shared.active_sessions.fetch_sub(1, Ordering::Relaxed);
    }
}

fn serve_session(shared: Arc<DaemonShared>, mut endpoint: RingEndpoint) {
    shared.accepted_sessions.fetch_add(1, Ordering::Relaxed);
    shared.active_sessions.fetch_add(1, Ordering::Relaxed);
    let _active_guard = ActiveSessionGuard {
        shared: Arc::clone(&shared),
    };

    let poll_interval = shared.config.session_poll_interval;
    let max_frame_bytes = endpoint.tx().max_msg_len() as usize;

    // Reusable per-session scratch buffers (zero allocation per RPC on the hot path!).
    let mut rx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut tx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut delivery_id_scratch = Vec::<u64>::with_capacity(64);

    // Phase 1: Version-negotiating `Hello` handshake.
    let (sandbox_id, negotiated_version) = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            endpoint.close();
            return;
        }
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(poll_interval)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => {
                endpoint.close();
                return;
            }
        }

        let frame = match decode_request_view(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let (code, msg) = err.to_wire();
                if encode_error_into(&mut tx_buf, WORKER_DATA_PROTO_VERSION, 0, code, &msg).is_ok()
                {
                    let _ = endpoint.send_blocking(&tx_buf, Some(Duration::from_secs(5)));
                }
                endpoint.close();
                return;
            }
        };

        let RequestView::Hello {
            min_version,
            max_version,
            sandbox_id,
        } = frame.request
        else {
            let _ = encode_error_into(
                &mut tx_buf,
                WORKER_DATA_PROTO_VERSION,
                frame.header.req_id,
                StatusCode::Protocol,
                "first RVDR request on session must be Hello",
            );
            let _ = endpoint.send_blocking(&tx_buf, Some(Duration::from_secs(5)));
            endpoint.close();
            return;
        };

        let negotiated = match negotiate_version(min_version, max_version) {
            Ok(v) => v,
            Err(err) => {
                let (code, msg) = err.to_wire();
                let _ = encode_error_into(
                    &mut tx_buf,
                    WORKER_DATA_PROTO_VERSION,
                    frame.header.req_id,
                    code,
                    &msg,
                );
                let _ = endpoint.send_blocking(&tx_buf, Some(Duration::from_secs(5)));
                endpoint.close();
                return;
            }
        };

        if encode_hello_ack_into(
            &mut tx_buf,
            negotiated,
            frame.header.req_id,
            negotiated,
            endpoint.tx().max_msg_len(),
        )
        .is_err()
            || endpoint
                .send_blocking(&tx_buf, Some(Duration::from_secs(5)))
                .is_err()
        {
            endpoint.close();
            return;
        }
        break (sandbox_id, negotiated);
    };

    // Phase 2: Main shared-memory request/response loop.
    loop {
        if shared.shutdown.load(Ordering::Acquire) {
            break;
        }
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(poll_interval)) {
            Ok(_) => {}
            Err(RingError::TimedOut) => continue,
            Err(_) => break,
        }

        shared.requests_handled.fetch_add(1, Ordering::Relaxed);

        let frame = match decode_request_view(&rx_buf) {
            Ok(f) => f,
            Err(err) => {
                let (code, msg) = err.to_wire();
                let _ = encode_error_into(&mut tx_buf, negotiated_version, 0, code, &msg);
                let _ = endpoint.send_blocking(&tx_buf, Some(Duration::from_secs(5)));
                break;
            }
        };

        let req_id = frame.header.req_id;
        if frame.header.version != negotiated_version {
            let err = WorkerDataError::UnsupportedVersion {
                found: frame.header.version,
                min: negotiated_version,
                max: negotiated_version,
            };
            let (code, msg) = err.to_wire();
            let _ = encode_error_into(&mut tx_buf, negotiated_version, req_id, code, &msg);
            let _ = endpoint.send_blocking(&tx_buf, Some(Duration::from_secs(5)));
            break;
        }

        let encode_res = handle_request(
            &shared,
            sandbox_id,
            negotiated_version,
            req_id,
            frame.request,
            max_frame_bytes,
            &mut tx_buf,
            &mut delivery_id_scratch,
        );

        if let Err(err) = encode_res {
            let (code, msg) = err.to_wire();
            if encode_error_into(&mut tx_buf, negotiated_version, req_id, code, &msg).is_err() {
                break;
            }
        }

        if tx_buf.len() > max_frame_bytes {
            let err = WorkerDataError::MessageTooLarge {
                len: tx_buf.len(),
                max: max_frame_bytes,
            };
            let (code, msg) = err.to_wire();
            if encode_error_into(&mut tx_buf, negotiated_version, req_id, code, &msg).is_err() {
                break;
            }
        }

        if send_with_shutdown(
            &mut endpoint,
            &tx_buf,
            &shared.shutdown,
            poll_interval,
            Duration::from_secs(10),
        )
        .is_err()
        {
            break;
        }
    }

    endpoint.close();
}

fn send_with_shutdown(
    endpoint: &mut RingEndpoint,
    msg: &[u8],
    shutdown: &AtomicBool,
    poll_interval: Duration,
    max_wait: Duration,
) -> Result<(), RingError> {
    let deadline = Instant::now() + max_wait;
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err(RingError::Closed);
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(RingError::TimedOut);
        }
        let step = deadline.duration_since(now).min(poll_interval);
        match endpoint.send_blocking(msg, Some(step)) {
            Ok(()) => return Ok(()),
            Err(RingError::TimedOut) => continue,
            Err(err) => return Err(err),
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_request(
    shared: &DaemonShared,
    sandbox_id: u64,
    version: u16,
    req_id: u64,
    req: RequestView<'_>,
    max_frame_bytes: usize,
    tx_buf: &mut Vec<u8>,
    delivery_id_scratch: &mut Vec<u64>,
) -> Result<(), WorkerDataError> {
    match req {
        RequestView::Hello { .. } => Err(WorkerDataError::Protocol(
            "unexpected duplicate Hello request".into(),
        )),
        RequestView::Ping => encode_pong_into(tx_buf, version, req_id),
        RequestView::RingCreateOrOpen { name, capacity } => {
            let (ring_id, ring) = shared.create_or_open_ring(name, capacity)?;
            let info = ring.info();
            encode_ring_opened_into(
                tx_buf,
                version,
                req_id,
                ring_id,
                info.earliest_seq,
                info.tail_seq,
                info.capacity,
            )
        }
        RequestView::RingAppendBatch { ring_id, items } => {
            let ring = shared.get_ring(ring_id)?;
            let (first_seq, last_seq, tail_seq) = ring.append_batch_slices(items);
            encode_ring_appended_into(tx_buf, version, req_id, first_seq, last_seq, tail_seq)
        }
        RequestView::RingFetch {
            ring_id,
            reader_id,
            max_items,
            max_bytes,
        } => {
            let ring = shared.get_ring(ring_id)?;
            ring.fetch_into_rvdr_frame(
                tx_buf,
                version,
                req_id,
                reader_id,
                max_items,
                max_bytes,
                max_frame_bytes,
            )
        }
        RequestView::RingSeek {
            ring_id,
            reader_id,
            target,
        } => {
            let ring = shared.get_ring(ring_id)?;
            match ring.seek(reader_id, target) {
                Ok((cursor, earliest_seq, tail_seq)) => {
                    encode_ring_seeked_into(tx_buf, version, req_id, cursor, earliest_seq, tail_seq)
                }
                Err(WorkerDataError::RingLagged {
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                }) => encode_ring_lagged_into(
                    tx_buf,
                    version,
                    req_id,
                    requested_seq,
                    earliest_seq,
                    tail_seq,
                ),
                Err(other) => Err(other),
            }
        }
        RequestView::QueueCreateOrOpen {
            name,
            capacity,
            default_visibility_ms,
        } => {
            let (queue_id, queue) =
                shared.create_or_open_queue(name, capacity, default_visibility_ms)?;
            encode_queue_opened_into(tx_buf, version, req_id, queue_id, queue.depth() as u32)
        }
        RequestView::QueuePutBatch { queue_id, items } => {
            let queue = shared.get_queue(queue_id)?;
            let (first_seq, count, depth) = queue.put_batch_slices(items)?;
            encode_queue_put_ack_into(tx_buf, version, req_id, first_seq, count, depth)
        }
        RequestView::QueueGet {
            queue_id,
            consumer_id,
            max_items,
            visibility_timeout_ms,
        } => {
            let queue = shared.get_queue(queue_id)?;
            let vis = if visibility_timeout_ms == 0 {
                None
            } else {
                Some(Duration::from_millis(visibility_timeout_ms))
            };
            let items = queue.get_capped_at(
                consumer_id,
                max_items as usize,
                max_frame_bytes,
                vis,
                Instant::now(),
            )?;
            encode_queue_deliveries_into(tx_buf, version, req_id, &items)
        }
        RequestView::QueueAck {
            queue_id,
            delivery_ids_raw,
            count,
        } => {
            let queue = shared.get_queue(queue_id)?;
            decode_u64_slice_into(delivery_ids_raw, count, delivery_id_scratch);
            let acked = queue.ack_batch(delivery_id_scratch);
            encode_queue_acked_into(tx_buf, version, req_id, acked)
        }
        RequestView::QueueNack {
            queue_id,
            delivery_ids_raw,
            count,
        } => {
            let queue = shared.get_queue(queue_id)?;
            decode_u64_slice_into(delivery_ids_raw, count, delivery_id_scratch);
            let nacked = queue.nack_batch(delivery_id_scratch);
            encode_queue_nacked_into(tx_buf, version, req_id, nacked)
        }
        RequestView::UpstreamRelay { object_id, payload } => {
            let guard = shared.upstream.read().unwrap_or_else(|e| e.into_inner());
            let relay = guard.as_ref().ok_or_else(|| {
                WorkerDataError::UpstreamUnavailable(
                    "no upstream data relay backend is configured".into(),
                )
            })?;
            let reply = relay.forward(sandbox_id, object_id, payload)?;
            encode_upstream_reply_into(tx_buf, version, req_id, &reply)
        }
    }
}

#[inline]
fn decode_u64_slice_into(raw: &[u8], count: usize, out: &mut Vec<u64>) {
    out.clear();
    out.reserve(count);
    for i in 0..count {
        let base = i * 8;
        let v = u64::from_le_bytes([
            raw[base],
            raw[base + 1],
            raw[base + 2],
            raw[base + 3],
            raw[base + 4],
            raw[base + 5],
            raw[base + 6],
            raw[base + 7],
        ]);
        out.push(v);
    }
}

/// CLI / worker-personality entry point (`rvisor-worker --personality data` and standalone
/// `rvisor-worker-data`), matching `rvisor_worker_pager::run_pager_main`.
pub fn run_data_relay_main(args: &[String]) -> Result<(), WorkerDataError> {
    let mut listen_path: Option<PathBuf> = None;
    let mut ring_capacity: u32 = DEFAULT_DATA_RING_CAPACITY;
    let mut max_msg_len: u32 = DEFAULT_DATA_MAX_MSG_LEN;
    let mut spin_iters: u32 = DEFAULT_DATA_SPIN_ITERS;
    let mut default_ring_capacity: u32 = 65_536;
    let mut default_queue_capacity: u32 = 65_536;
    let mut visibility_timeout_ms: u64 = 30_000;
    let mut exit_after_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                println!(
                    "rvisor-worker-data (v{})\n\n\
                     USAGE:\n  \
                     rvisor-worker-data --listen unix://<PATH> [--ring-capacity <BYTES>]\n                     \
                     [--max-msg-len <BYTES>] [--spin-iters <N>]\n                     \
                     [--default-ring-entries <N>] [--default-queue-entries <N>]\n                     \
                     [--visibility-timeout-ms <MS>] [--exit-after-ms <MS>]",
                    env!("CARGO_PKG_VERSION")
                );
                return Ok(());
            }
            "-V" | "--version" => {
                println!("rvisor-worker-data {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--listen" => {
                let raw = next_arg(args, &mut i, "--listen")?;
                listen_path = Some(parse_unix_listen_addr(&raw)?);
            }
            "--socket" => {
                let raw = next_arg(args, &mut i, "--socket")?;
                listen_path = Some(PathBuf::from(raw));
            }
            "--ring-capacity" => {
                let raw = next_arg(args, &mut i, "--ring-capacity")?;
                ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --ring-capacity {raw:?}: {e}"))
                })?;
            }
            "--max-msg-len" => {
                let raw = next_arg(args, &mut i, "--max-msg-len")?;
                max_msg_len = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --max-msg-len {raw:?}: {e}"))
                })?;
            }
            "--spin-iters" => {
                let raw = next_arg(args, &mut i, "--spin-iters")?;
                spin_iters = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --spin-iters {raw:?}: {e}"))
                })?;
            }
            "--default-ring-entries" => {
                let raw = next_arg(args, &mut i, "--default-ring-entries")?;
                default_ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-ring-entries {raw:?}: {e}"
                    ))
                })?;
            }
            "--default-queue-entries" => {
                let raw = next_arg(args, &mut i, "--default-queue-entries")?;
                default_queue_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-queue-entries {raw:?}: {e}"
                    ))
                })?;
            }
            "--visibility-timeout-ms" => {
                let raw = next_arg(args, &mut i, "--visibility-timeout-ms")?;
                visibility_timeout_ms = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --visibility-timeout-ms {raw:?}: {e}"
                    ))
                })?;
            }
            "--exit-after-ms" => {
                let raw = next_arg(args, &mut i, "--exit-after-ms")?;
                exit_after_ms = Some(raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --exit-after-ms {raw:?}: {e}"))
                })?);
            }
            other => {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "unknown CLI argument: {other:?} (try --help)"
                )));
            }
        }
        i += 1;
    }

    let listen_path = listen_path.ok_or_else(|| {
        WorkerDataError::InvalidConfig("missing required --listen unix://<PATH> argument".into())
    })?;

    let ring_cfg = RingConfig::new(ring_capacity, max_msg_len)?.with_spin_iters(spin_iters);
    let cfg = WorkerDataConfig {
        ring_config: RingPairConfig::symmetric(ring_cfg),
        default_ring_capacity,
        default_queue_capacity,
        default_visibility_timeout: Duration::from_millis(visibility_timeout_ms),
        ..WorkerDataConfig::default()
    };

    let daemon = WorkerDataDaemon::new(cfg)?;
    let handle = daemon.start_unix(&listen_path)?;

    if let Some(ms) = exit_after_ms {
        let deadline = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    } else {
        // Run until stdin closes (standard supervisor lifecycle when spawned by rvisor-worker).
        let mut buf = [0u8; 16];
        let stdin = std::io::stdin();
        loop {
            match std::io::Read::read(&mut stdin.lock(), &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }

    handle.shutdown();
    Ok(())
}

fn parse_unix_listen_addr(raw: &str) -> Result<PathBuf, WorkerDataError> {
    let path_str = if let Some(rest) = raw.strip_prefix("unix://") {
        rest
    } else if raw.contains("://") {
        return Err(WorkerDataError::InvalidConfig(format!(
            "unsupported listen scheme in {raw:?}: expected unix://<PATH>"
        )));
    } else {
        raw
    };
    if path_str.is_empty() {
        return Err(WorkerDataError::InvalidConfig(
            "listen Unix socket path must not be empty".into(),
        ));
    }
    Ok(PathBuf::from(path_str))
}

fn next_arg(args: &[String], idx: &mut usize, flag: &str) -> Result<String, WorkerDataError> {
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| WorkerDataError::InvalidConfig(format!("flag {flag} requires a value")))
}
