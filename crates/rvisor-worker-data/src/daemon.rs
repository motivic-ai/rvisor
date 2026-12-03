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
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_protocol::JobId;
use rvisor_ring::{
    PeerCred, RingConfig, RingEndpoint, RingError, RingPair, RingPairConfig, SpinPolicy, peer_cred,
};

use crate::error::{StatusCode, WorkerDataError};
use crate::mtls::{
    DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME, DEFAULT_SVID_RELOAD_INTERVAL_MS,
    build_data_upstream_client_tls, map_pem_svid_error, parse_server_name, spawn_tls_reloader,
};
use crate::proto::{
    DEFAULT_DATA_MAX_MSG_LEN, DEFAULT_DATA_RING_CAPACITY, DEFAULT_DATA_SPIN_BUDGET,
    DEFAULT_DATA_SPIN_ITERS, RVDR_HEADER_LEN, RequestView, WORKER_DATA_PROTO_VERSION,
    decode_request_view, default_data_ring_pair_config, encode_error_into, encode_hello_ack_into,
    encode_pong_into, encode_queue_acked_into, encode_queue_deliveries_into,
    encode_queue_nacked_into, encode_queue_opened_into, encode_queue_put_ack_into,
    encode_ring_appended_into, encode_ring_lagged_into, encode_ring_opened_into,
    encode_ring_seeked_into, encode_upstream_reply_into, negotiate_version, truncate_utf8,
};
use crate::shm_queue::{
    LocalMultiReaderQueue, LocalQueueSnapshot, MAX_VISIBILITY_TIMEOUT, MAX_VISIBILITY_TIMEOUT_MS,
};
use crate::shm_ring::{LocalRing, LocalRingSnapshot};
use crate::upstream::{SocketDataUpstreamRelay, UpstreamEndpoint, parse_endpoint_list};
use rvisor_infra_svid::pem::{PemSvidReloader, SvidPemPaths, load_svid_from_pem_files};

/// Socket timeout applied only during the initial Unix-socket `RingPair` `SCM_RIGHTS` handshake.
const HANDSHAKE_SOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// Default bounded drain timeout used by [`WorkerDataHandle::shutdown`].
pub const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);

/// Default upper bound on per-Ring entry retention capacity (`1,048,576` entries).
pub const DEFAULT_MAX_RING_CAPACITY: u32 = 1_048_576;

/// Default upper bound on per-Queue entry capacity (`1,048,576` entries).
pub const DEFAULT_MAX_QUEUE_CAPACITY: u32 = 1_048_576;

/// Default maximum number of distinct local Rings per daemon.
pub const DEFAULT_MAX_RINGS: usize = 1024;

/// Default maximum number of distinct local Queues per daemon.
pub const DEFAULT_MAX_QUEUES: usize = 1024;

/// Default maximum number of concurrent client sessions per daemon.
pub const DEFAULT_MAX_SESSIONS: usize = 1024;

/// Default maximum number of distinct `(job_id, reader_id)` cursors tracked per Ring.
pub const DEFAULT_MAX_READERS_PER_RING: usize = 1024;

/// Default maximum time a newly attached session has to send its initial `Hello` frame.
pub const DEFAULT_HELLO_TIMEOUT: Duration = Duration::from_secs(5);

/// Optional upstream forwarding hook installed on [`WorkerDataDaemon`] for remote data objects
/// (e.g. forwarding `RVDT` payloads to `rvisor-infra-data` across the cluster).
pub trait UpstreamDataRelay: Send + Sync {
    /// Forward an opaque binary payload for `object_id` on behalf of `job_id`.
    fn forward(
        &self,
        job_id: JobId,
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
    /// Pre-sleep spin policy applied to daemon-side ring halves accepted on Unix connections.
    pub ring_spin_policy: SpinPolicy,
    /// Default bounded entry retention for newly created local Rings when caller passes `0`.
    pub default_ring_capacity: u32,
    /// Hard upper bound on client-requested local Ring capacity (defends against remote OOM).
    pub max_ring_capacity: u32,
    /// Default bounded capacity for newly created local Queues when caller passes `0`.
    pub default_queue_capacity: u32,
    /// Hard upper bound on client-requested local Queue capacity (defends against remote OOM).
    pub max_queue_capacity: u32,
    /// Maximum number of distinct local Rings allowed in the daemon catalog.
    pub max_rings: usize,
    /// Maximum number of distinct local Queues allowed in the daemon catalog.
    pub max_queues: usize,
    /// Maximum number of concurrent client sessions accepted by the daemon.
    pub max_sessions: usize,
    /// Maximum number of distinct `(job_id, reader_id)` cursors tracked per Ring.
    pub max_readers_per_ring: usize,
    /// Default visibility timeout for newly created local Queues when caller passes `0`.
    pub default_visibility_timeout: Duration,
    /// Maximum time a newly attached session may remain idle before sending `Hello`.
    pub hello_timeout: Duration,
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
            ring_spin_policy: SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET),
            default_ring_capacity: 65_536,
            max_ring_capacity: DEFAULT_MAX_RING_CAPACITY,
            default_queue_capacity: 65_536,
            max_queue_capacity: DEFAULT_MAX_QUEUE_CAPACITY,
            max_rings: DEFAULT_MAX_RINGS,
            max_queues: DEFAULT_MAX_QUEUES,
            max_sessions: DEFAULT_MAX_SESSIONS,
            max_readers_per_ring: DEFAULT_MAX_READERS_PER_RING,
            default_visibility_timeout: Duration::from_secs(30),
            hello_timeout: DEFAULT_HELLO_TIMEOUT,
            session_poll_interval: Duration::from_millis(25),
            peer_cred_validator: None,
        }
    }
}

impl fmt::Debug for WorkerDataConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerDataConfig")
            .field("ring_config", &self.ring_config)
            .field("ring_spin_policy", &self.ring_spin_policy)
            .field("default_ring_capacity", &self.default_ring_capacity)
            .field("max_ring_capacity", &self.max_ring_capacity)
            .field("default_queue_capacity", &self.default_queue_capacity)
            .field("max_queue_capacity", &self.max_queue_capacity)
            .field("max_rings", &self.max_rings)
            .field("max_queues", &self.max_queues)
            .field("max_sessions", &self.max_sessions)
            .field("max_readers_per_ring", &self.max_readers_per_ring)
            .field(
                "default_visibility_timeout",
                &self.default_visibility_timeout,
            )
            .field("hello_timeout", &self.hello_timeout)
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

/// Named local Ring entry captured inside [`WorkerDataSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedRingSnapshot {
    pub id: u64,
    pub name: String,
    pub state: LocalRingSnapshot,
}

/// Named local Queue entry captured inside [`WorkerDataSnapshot`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NamedQueueSnapshot {
    pub id: u64,
    pub name: String,
    pub state: LocalQueueSnapshot,
}

/// Complete portable snapshot of [`WorkerDataDaemon`]'s local Rings and Queues for side-by-side
/// `vN -> v(N+1)` worker daemon upgrade handover with zero data loss.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WorkerDataSnapshot {
    pub next_object_id: u64,
    pub next_delivery_id: u64,
    pub rings: Vec<NamedRingSnapshot>,
    pub queues: Vec<NamedQueueSnapshot>,
}

#[derive(Clone, Debug)]
struct SocketOwner {
    path: PathBuf,
    /// `(st_dev, st_ino)` of the Unix socket bound by this daemon; unlink on shutdown only
    /// proceeds if the path on disk still refers to this exact inode.
    inode: Option<(u64, u64)>,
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
    /// Daemon-wide monotonic queue delivery ID generator preventing cross-queue ID collisions.
    next_delivery_id: Arc<AtomicU64>,
    accepted_sessions: AtomicU64,
    active_sessions: AtomicU64,
    requests_handled: AtomicU64,
    shutdown: AtomicBool,
}

impl DaemonShared {
    fn try_acquire_session_slot(self: &Arc<Self>) -> Option<SessionPermit> {
        loop {
            let cur = self.active_sessions.load(Ordering::Acquire);
            if cur as usize >= self.config.max_sessions {
                return None;
            }
            if self
                .active_sessions
                .compare_exchange(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Some(SessionPermit {
                    shared: Arc::clone(self),
                });
            }
        }
    }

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
        if requested_capacity > self.config.max_ring_capacity {
            return Err(WorkerDataError::InvalidRequest(format!(
                "requested ring capacity {requested_capacity} exceeds max_ring_capacity {}",
                self.config.max_ring_capacity
            )));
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
        if cat.rings.len() >= self.config.max_rings {
            return Err(WorkerDataError::InvalidRequest(format!(
                "ring limit {} reached",
                self.config.max_rings
            )));
        }
        let cap = if requested_capacity == 0 {
            self.config.default_ring_capacity
        } else {
            requested_capacity
        };
        let ring = Arc::new(LocalRing::with_max_readers(
            cap,
            self.config.max_readers_per_ring,
        )?);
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
        if requested_capacity > self.config.max_queue_capacity {
            return Err(WorkerDataError::InvalidRequest(format!(
                "requested queue capacity {requested_capacity} exceeds max_queue_capacity {}",
                self.config.max_queue_capacity
            )));
        }
        if default_visibility_ms > MAX_VISIBILITY_TIMEOUT_MS {
            return Err(WorkerDataError::InvalidRequest(format!(
                "default visibility timeout {default_visibility_ms}ms exceeds maximum {MAX_VISIBILITY_TIMEOUT_MS}ms"
            )));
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
        if cat.queues.len() >= self.config.max_queues {
            return Err(WorkerDataError::InvalidRequest(format!(
                "queue limit {} reached",
                self.config.max_queues
            )));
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
        let queue = Arc::new(LocalMultiReaderQueue::with_delivery_id_generator(
            cap,
            vis,
            Arc::clone(&self.next_delivery_id),
        )?);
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
        if config.max_ring_capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_ring_capacity must be >= 1".into(),
            ));
        }
        if config.default_ring_capacity == 0
            || config.default_ring_capacity > config.max_ring_capacity
        {
            return Err(WorkerDataError::InvalidConfig(format!(
                "default_ring_capacity ({}) must be in 1..={}",
                config.default_ring_capacity, config.max_ring_capacity
            )));
        }
        if config.max_queue_capacity == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_queue_capacity must be >= 1".into(),
            ));
        }
        if config.default_queue_capacity == 0
            || config.default_queue_capacity > config.max_queue_capacity
        {
            return Err(WorkerDataError::InvalidConfig(format!(
                "default_queue_capacity ({}) must be in 1..={}",
                config.default_queue_capacity, config.max_queue_capacity
            )));
        }
        if config.max_rings == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_rings must be >= 1".into(),
            ));
        }
        if config.max_queues == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_queues must be >= 1".into(),
            ));
        }
        if config.max_sessions == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_sessions must be >= 1".into(),
            ));
        }
        if config.max_readers_per_ring == 0 {
            return Err(WorkerDataError::InvalidConfig(
                "max_readers_per_ring must be >= 1".into(),
            ));
        }
        if config.default_visibility_timeout > MAX_VISIBILITY_TIMEOUT {
            return Err(WorkerDataError::InvalidConfig(format!(
                "default_visibility_timeout {}ms exceeds maximum {}ms",
                config.default_visibility_timeout.as_millis(),
                MAX_VISIBILITY_TIMEOUT_MS
            )));
        }
        if config.hello_timeout.is_zero() {
            return Err(WorkerDataError::InvalidConfig(
                "hello_timeout must be > 0".into(),
            ));
        }
        Ok(Self {
            shared: Arc::new(DaemonShared {
                config,
                catalog: RwLock::new(ObjectCatalog::new()),
                upstream: RwLock::new(None),
                next_delivery_id: Arc::new(AtomicU64::new(1)),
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
        self.start_with_listener(listener, Some(path))
    }

    /// Construct a new [`WorkerDataDaemon`] and adopt a pre-bound / `SCM_RIGHTS`-transferred
    /// [`UnixListener`] directly without unlinking `socket_path` on startup.
    ///
    /// Intended for side-by-side worker upgrades (`vN -> v(N+1)`) where the successor adopts the
    /// live listening socket FD directly.
    pub fn bind_with_listener(
        listener: UnixListener,
        socket_path: Option<PathBuf>,
        config: WorkerDataConfig,
    ) -> Result<WorkerDataHandle, WorkerDataError> {
        let daemon = Self::new(config)?;
        daemon.start_with_listener(listener, socket_path)
    }

    /// Start serving client/warden handshakes on an already-bound [`UnixListener`] without
    /// unlinking `socket_path` on startup.
    ///
    /// If `socket_path` is `Some`, its current `(st_dev, st_ino)` is recorded so shutdown/drop
    /// will only unlink the path if it still refers to that exact socket inode and was not
    /// handed over via [`WorkerDataHandle::detach_socket_path`] or [`WorkerDataHandle::handover`].
    pub fn start_with_listener(
        &self,
        listener: UnixListener,
        socket_path: Option<PathBuf>,
    ) -> Result<WorkerDataHandle, WorkerDataError> {
        let socket_owner = socket_path.map(|path| {
            let inode = fs::symlink_metadata(&path).ok().map(|m| (m.dev(), m.ino()));
            SocketOwner { path, inode }
        });
        listener.set_nonblocking(true)?;
        let handover_clone = listener.try_clone()?;
        let shared = Arc::clone(&self.shared);
        let sessions = Arc::new(Mutex::new(Vec::<JoinHandle<()>>::new()));
        let sessions_accept = Arc::clone(&sessions);
        let listener_thread = thread::Builder::new()
            .name("worker-data-accept".into())
            .spawn(move || accept_unix_loop(listener, shared, sessions_accept))?;

        Ok(WorkerDataHandle {
            daemon: self.clone(),
            socket_owner: Mutex::new(socket_owner),
            listener: Mutex::new(Some(handover_clone)),
            listener_thread: Mutex::new(Some(listener_thread)),
            session_threads: sessions,
        })
    }

    /// Start an in-process handle (without binding a Unix socket) that can accept directly attached
    /// [`RingEndpoint`]s and joins all session threads cleanly on `Drop`.
    pub fn start_in_process(&self) -> WorkerDataHandle {
        WorkerDataHandle {
            daemon: self.clone(),
            socket_owner: Mutex::new(None),
            listener: Mutex::new(None),
            listener_thread: Mutex::new(None),
            session_threads: Arc::new(Mutex::new(Vec::new())),
        }
    }

    /// Export a complete portable [`WorkerDataSnapshot`] of all local Rings (entries, sequence
    /// bounds, per-reader cursors) and Queues (ready + in-flight items, metadata) for side-by-side
    /// `vN -> v(N+1)` daemon handover.
    pub fn export_state(&self) -> WorkerDataSnapshot {
        let cat = self
            .shared
            .catalog
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let mut rings: Vec<NamedRingSnapshot> = cat
            .rings_by_name
            .iter()
            .filter_map(|(name, &id)| {
                let ring = cat.rings.get(&id)?;
                Some(NamedRingSnapshot {
                    id,
                    name: name.clone(),
                    state: ring.export_snapshot(),
                })
            })
            .collect();
        rings.sort_by_key(|r| r.id);

        let mut queues: Vec<NamedQueueSnapshot> = cat
            .queues_by_name
            .iter()
            .filter_map(|(name, &id)| {
                let queue = cat.queues.get(&id)?;
                Some(NamedQueueSnapshot {
                    id,
                    name: name.clone(),
                    state: queue.export_snapshot(),
                })
            })
            .collect();
        queues.sort_by_key(|q| q.id);

        WorkerDataSnapshot {
            next_object_id: cat.next_id,
            next_delivery_id: self.shared.next_delivery_id.load(Ordering::Acquire),
            rings,
            queues,
        }
    }

    /// Atomically import a [`WorkerDataSnapshot`] (e.g. from a draining `vN` daemon) into this
    /// daemon's catalog, validating limits and invariants before replacing state.
    pub fn import_state(&self, snapshot: WorkerDataSnapshot) -> Result<(), WorkerDataError> {
        if snapshot.rings.len() > self.shared.config.max_rings {
            return Err(WorkerDataError::InvalidConfig(format!(
                "snapshot ring count {} exceeds max_rings {}",
                snapshot.rings.len(),
                self.shared.config.max_rings
            )));
        }
        if snapshot.queues.len() > self.shared.config.max_queues {
            return Err(WorkerDataError::InvalidConfig(format!(
                "snapshot queue count {} exceeds max_queues {}",
                snapshot.queues.len(),
                self.shared.config.max_queues
            )));
        }

        let mut new_rings_by_name = HashMap::with_capacity(snapshot.rings.len());
        let mut new_rings = HashMap::with_capacity(snapshot.rings.len());
        let mut max_id = 0u64;

        for r in snapshot.rings {
            if r.name.is_empty() {
                return Err(WorkerDataError::InvalidConfig(
                    "snapshot ring name must not be empty".into(),
                ));
            }
            if r.state.capacity > self.shared.config.max_ring_capacity {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "snapshot ring {:?} capacity {} exceeds max_ring_capacity {}",
                    r.name, r.state.capacity, self.shared.config.max_ring_capacity
                )));
            }
            if r.state.max_readers > self.shared.config.max_readers_per_ring {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "snapshot ring {:?} max_readers {} exceeds max_readers_per_ring {}",
                    r.name, r.state.max_readers, self.shared.config.max_readers_per_ring
                )));
            }
            if new_rings_by_name.contains_key(&r.name) || new_rings.contains_key(&r.id) {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "duplicate ring {:?} (id={}) in snapshot",
                    r.name, r.id
                )));
            }
            let ring = Arc::new(LocalRing::from_snapshot(r.state)?);
            max_id = max_id.max(r.id);
            new_rings_by_name.insert(r.name, r.id);
            new_rings.insert(r.id, ring);
        }

        let mut new_queues_by_name = HashMap::with_capacity(snapshot.queues.len());
        let mut new_queues = HashMap::with_capacity(snapshot.queues.len());
        let delivery_gen = Arc::clone(&self.shared.next_delivery_id);

        for q in snapshot.queues {
            if q.name.is_empty() {
                return Err(WorkerDataError::InvalidConfig(
                    "snapshot queue name must not be empty".into(),
                ));
            }
            if q.state.capacity > self.shared.config.max_queue_capacity as usize {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "snapshot queue {:?} capacity {} exceeds max_queue_capacity {}",
                    q.name, q.state.capacity, self.shared.config.max_queue_capacity
                )));
            }
            if new_queues_by_name.contains_key(&q.name)
                || new_queues.contains_key(&q.id)
                || new_rings.contains_key(&q.id)
            {
                return Err(WorkerDataError::InvalidConfig(format!(
                    "duplicate queue {:?} (id={}) in snapshot",
                    q.name, q.id
                )));
            }
            let queue = Arc::new(LocalMultiReaderQueue::from_snapshot(
                q.state,
                Arc::clone(&delivery_gen),
            )?);
            max_id = max_id.max(q.id);
            new_queues_by_name.insert(q.name, q.id);
            new_queues.insert(q.id, queue);
        }

        let next_id = snapshot.next_object_id.max(max_id.saturating_add(1)).max(1);
        self.shared
            .next_delivery_id
            .fetch_max(snapshot.next_delivery_id.max(1), Ordering::AcqRel);

        let mut cat = self
            .shared
            .catalog
            .write()
            .unwrap_or_else(|e| e.into_inner());
        cat.next_id = next_id;
        cat.rings_by_name = new_rings_by_name;
        cat.rings = new_rings;
        cat.queues_by_name = new_queues_by_name;
        cat.queues = new_queues;
        Ok(())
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
/// file (only if its on-disk inode still matches this daemon's bound socket and it was not handed
/// over), and joins every spawned thread cleanly on [`Drop`].
pub struct WorkerDataHandle {
    daemon: WorkerDataDaemon,
    socket_owner: Mutex<Option<SocketOwner>>,
    listener: Mutex<Option<UnixListener>>,
    listener_thread: Mutex<Option<JoinHandle<()>>>,
    session_threads: Arc<Mutex<Vec<JoinHandle<()>>>>,
}

impl fmt::Debug for WorkerDataHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sock = self.socket_path();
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

    /// Bound Unix domain socket path, if started via [`WorkerDataDaemon::start_unix`] or
    /// [`WorkerDataDaemon::bind_with_listener`] with a path (and not yet detached/handed over).
    pub fn socket_path(&self) -> Option<PathBuf> {
        self.socket_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|o| o.path.clone())
    }

    /// Disarm socket-path unlinking on shutdown/drop, returning the previously owned path (if any).
    ///
    /// Call this before shutting down a draining `vN` daemon when a successor `v(N+1)` owns the
    /// same socket path.
    pub fn detach_socket_path(&self) -> Option<PathBuf> {
        self.socket_owner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            .map(|o| o.path)
    }

    /// Hand over the active [`UnixListener`] FD (cloned) and socket path to a side-by-side
    /// successor `v(N+1)`, disarming socket-path unlinking on this `vN` handle so shutting down
    /// `vN` can never delete the handed-over socket.
    pub fn handover(&self) -> Result<(UnixListener, Option<PathBuf>), WorkerDataError> {
        let guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
        let listener = guard.as_ref().ok_or(WorkerDataError::Closed)?;
        let listener_clone = listener.try_clone()?;
        let path = self.detach_socket_path();
        Ok((listener_clone, path))
    }

    /// Export a complete portable [`WorkerDataSnapshot`] of all local Rings and Queues.
    pub fn export_state(&self) -> WorkerDataSnapshot {
        self.daemon.export_state()
    }

    /// Atomically import a [`WorkerDataSnapshot`] into this running daemon.
    pub fn import_state(&self, snapshot: WorkerDataSnapshot) -> Result<(), WorkerDataError> {
        self.daemon.import_state(snapshot)
    }

    /// Block until `stop` becomes `true` (or shutdown is triggered), then perform a clean bounded
    /// drain and shutdown.
    pub fn serve_until(&self, stop: &AtomicBool) {
        let sleep_step = self
            .daemon
            .shared
            .config
            .session_poll_interval
            .clamp(Duration::from_millis(1), Duration::from_millis(25));
        while !stop.load(Ordering::Acquire) && !self.daemon.shared.shutdown.load(Ordering::Acquire)
        {
            thread::sleep(sleep_step);
        }
        self.shutdown();
    }

    /// Attach a pre-established [`RingEndpoint`] (e.g. from [`RingPair::create`]) directly to this
    /// running daemon on a tracked session thread.
    pub fn attach_endpoint(&self, endpoint: RingEndpoint) -> Result<(), WorkerDataError> {
        let shared = Arc::clone(&self.daemon.shared);
        if shared.shutdown.load(Ordering::Acquire) {
            return Err(WorkerDataError::Closed);
        }
        reap_finished_sessions(&self.session_threads);
        let Some(permit) = shared.try_acquire_session_slot() else {
            return Err(WorkerDataError::InvalidRequest(format!(
                "max concurrent sessions ({}) reached",
                shared.config.max_sessions
            )));
        };
        let handle = thread::Builder::new()
            .name("worker-data-sess".into())
            .spawn(move || serve_session(shared, endpoint, permit))?;
        push_session_handle(&self.session_threads, handle);
        Ok(())
    }

    /// Return current daemon statistics.
    pub fn stats(&self) -> WorkerDataStats {
        self.daemon.stats()
    }

    /// Stop the listener and all active sessions cleanly, unlinking the Unix socket only if its
    /// on-disk inode still matches this daemon's bound socket, and joining every thread within
    /// [`DEFAULT_SHUTDOWN_TIMEOUT`]. Idempotent.
    pub fn shutdown(&self) {
        let _ = self.shutdown_with_timeout(DEFAULT_SHUTDOWN_TIMEOUT);
    }

    /// Stop the listener and all active sessions cleanly, joining every thread within `timeout`.
    ///
    /// Returns `true` if the listener and all session threads exited and were joined within
    /// `timeout`, or `false` if any thread was still running when `timeout` elapsed. Idempotent.
    pub fn shutdown_with_timeout(&self, timeout: Duration) -> bool {
        self.daemon.shared.shutdown.store(true, Ordering::SeqCst);
        let deadline = Instant::now().checked_add(timeout);

        // Release our cloned listener FD and claim socket ownership atomically under the same
        // lock ordering (`listener` -> `socket_owner`) as `handover()` so a concurrent handover
        // cannot lose its socket to unlink.
        let owned_sock = {
            let mut listener_guard = self.listener.lock().unwrap_or_else(|e| e.into_inner());
            let _ = listener_guard.take();
            self.socket_owner
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
        };

        let mut all_joined = true;

        let listener_handle = self
            .listener_thread
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = listener_handle
            && let Some(unfinished) = try_join_handle_bounded(handle, deadline)
        {
            *self
                .listener_thread
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(unfinished);
            all_joined = false;
        }

        // Inode-safe unlink: only remove the socket path if it still refers to the exact
        // `(st_dev, st_ino)` bound by this daemon (and was not detached/handed over).
        if let Some(owned) = owned_sock
            && let Some((expected_dev, expected_ino)) = owned.inode
            && let Ok(meta) = fs::symlink_metadata(&owned.path)
            && meta.dev() == expected_dev
            && meta.ino() == expected_ino
        {
            let _ = fs::remove_file(&owned.path);
        }

        let mut handles = std::mem::take(
            &mut *self
                .session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        );
        let mut remaining = Vec::new();
        while let Some(h) = handles.pop() {
            if let Some(unfinished) = try_join_handle_bounded(h, deadline) {
                remaining.push(unfinished);
                all_joined = false;
            }
        }
        if !remaining.is_empty() {
            self.session_threads
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .extend(remaining);
        }
        all_joined
    }
}

fn try_join_handle_bounded(
    handle: JoinHandle<()>,
    deadline: Option<Instant>,
) -> Option<JoinHandle<()>> {
    loop {
        if handle.is_finished() {
            let _ = handle.join();
            return None;
        }
        if let Some(dl) = deadline
            && Instant::now() >= dl
        {
            return Some(handle);
        }
        thread::sleep(Duration::from_millis(1));
    }
}

impl Drop for WorkerDataHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn reap_finished_sessions(threads: &Mutex<Vec<JoinHandle<()>>>) {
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
    let idle_sleep = shared
        .config
        .session_poll_interval
        .clamp(Duration::from_millis(1), Duration::from_millis(5));

    while !shared.shutdown.load(Ordering::Acquire) {
        match listener.accept() {
            Ok((stream, _addr)) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                reap_finished_sessions(&sessions);
                let Some(permit) = shared.try_acquire_session_slot() else {
                    drop(stream);
                    continue;
                };
                if stream.set_nonblocking(false).is_err() {
                    drop(permit);
                    drop(stream);
                    continue;
                }

                let conn_shared = Arc::clone(&shared);
                if let Ok(handle) = thread::Builder::new()
                    .name("worker-data-unix-sess".into())
                    .spawn(move || {
                        let _ = stream.set_read_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));
                        let _ = stream.set_write_timeout(Some(HANDSHAKE_SOCK_TIMEOUT));

                        // Authenticate connecting peer credentials via `SO_PEERCRED` before
                        // allocating shared-memory rings.
                        let Ok(cred) = peer_cred(&stream) else {
                            return;
                        };
                        if let Some(validator) = &conn_shared.config.peer_cred_validator
                            && validator(cred).is_err()
                        {
                            return;
                        }

                        // Daemon creates the sealed `RingPair` with daemon-enforced size quotas
                        // and passes the client half's 6 fds over `SCM_RIGHTS`.
                        let mut ring_config = conn_shared.config.ring_config;
                        ring_config.req.spin = conn_shared.config.ring_spin_policy;
                        ring_config.resp.spin = conn_shared.config.ring_spin_policy;
                        let Ok(endpoint) = RingPair::send_to_peer(&stream, ring_config) else {
                            return;
                        };
                        // Clear handshake timeouts and immediately drop the duplicate Unix socket
                        // FD (RingEndpoint already owns its companion clone) so sessions never
                        // leak an extra FD.
                        let _ = stream.set_read_timeout(None);
                        let _ = stream.set_write_timeout(None);
                        drop(stream);

                        serve_session(conn_shared, endpoint, permit);
                    })
                {
                    push_session_handle(&sessions, handle);
                }
            }
            Err(err) if err.kind() == ErrorKind::WouldBlock => {
                reap_finished_sessions(&sessions);
                thread::sleep(idle_sleep);
            }
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(_) => {
                if shared.shutdown.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(idle_sleep);
            }
        }
    }
}

struct SessionPermit {
    shared: Arc<DaemonShared>,
}

impl Drop for SessionPermit {
    fn drop(&mut self) {
        self.shared.active_sessions.fetch_sub(1, Ordering::AcqRel);
    }
}

fn encode_error_fitting_frame(
    out: &mut Vec<u8>,
    version: u16,
    req_id: u64,
    code: StatusCode,
    message: &str,
    max_frame_bytes: usize,
) -> Result<(), WorkerDataError> {
    let max_msg_bytes = max_frame_bytes.saturating_sub(RVDR_HEADER_LEN + 6);
    let capped = truncate_utf8(message, max_msg_bytes);
    encode_error_into(out, version, req_id, code, capped)
}

fn serve_session(shared: Arc<DaemonShared>, mut endpoint: RingEndpoint, _permit: SessionPermit) {
    shared.accepted_sessions.fetch_add(1, Ordering::Relaxed);

    let poll_interval = shared
        .config
        .session_poll_interval
        .max(Duration::from_millis(1));
    let max_frame_bytes = endpoint.tx().max_msg_len() as usize;

    // Reusable per-session scratch buffers (zero allocation per RPC on the hot path!).
    let mut rx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut tx_buf = Vec::with_capacity(max_frame_bytes.min(64 * 1024));
    let mut delivery_id_scratch = Vec::<u64>::with_capacity(64);

    // Phase 1: Version-negotiating `Hello` handshake (bounded by `hello_timeout`).
    let hello_deadline = Instant::now().checked_add(shared.config.hello_timeout);
    let (job_id, negotiated_version) = loop {
        if shared.shutdown.load(Ordering::Acquire) {
            endpoint.close();
            return;
        }
        let step = match hello_deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    endpoint.close();
                    return;
                }
                dl.duration_since(now).min(poll_interval)
            }
            None => poll_interval,
        };
        rx_buf.clear();
        match endpoint.recv_blocking(&mut rx_buf, Some(step)) {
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
                if encode_error_fitting_frame(
                    &mut tx_buf,
                    WORKER_DATA_PROTO_VERSION,
                    0,
                    code,
                    &msg,
                    max_frame_bytes,
                )
                .is_ok()
                {
                    let _ = send_with_shutdown(
                        &mut endpoint,
                        &tx_buf,
                        &shared.shutdown,
                        poll_interval,
                        Duration::from_secs(5),
                    );
                }
                endpoint.close();
                return;
            }
        };

        let RequestView::Hello {
            min_version,
            max_version,
            job_id,
        } = frame.request
        else {
            if encode_error_fitting_frame(
                &mut tx_buf,
                WORKER_DATA_PROTO_VERSION,
                frame.header.req_id,
                StatusCode::Protocol,
                "first RVDR request on session must be Hello",
                max_frame_bytes,
            )
            .is_ok()
            {
                let _ = send_with_shutdown(
                    &mut endpoint,
                    &tx_buf,
                    &shared.shutdown,
                    poll_interval,
                    Duration::from_secs(5),
                );
            }
            endpoint.close();
            return;
        };

        // decode_request_view has already refused a range without a common version.
        let Ok(negotiated) = negotiate_version(min_version, max_version) else {
            endpoint.close();
            return;
        };

        if encode_hello_ack_into(
            &mut tx_buf,
            negotiated,
            frame.header.req_id,
            negotiated,
            endpoint.tx().max_msg_len(),
        )
        .is_err()
            || send_with_shutdown(
                &mut endpoint,
                &tx_buf,
                &shared.shutdown,
                poll_interval,
                Duration::from_secs(5),
            )
            .is_err()
        {
            endpoint.close();
            return;
        }
        break (job_id, negotiated);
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
                if encode_error_fitting_frame(
                    &mut tx_buf,
                    negotiated_version,
                    0,
                    code,
                    &msg,
                    max_frame_bytes,
                )
                .is_ok()
                {
                    let _ = send_with_shutdown(
                        &mut endpoint,
                        &tx_buf,
                        &shared.shutdown,
                        poll_interval,
                        Duration::from_secs(5),
                    );
                }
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
            if encode_error_fitting_frame(
                &mut tx_buf,
                negotiated_version,
                req_id,
                code,
                &msg,
                max_frame_bytes,
            )
            .is_ok()
            {
                let _ = send_with_shutdown(
                    &mut endpoint,
                    &tx_buf,
                    &shared.shutdown,
                    poll_interval,
                    Duration::from_secs(5),
                );
            }
            break;
        }

        let pure_read = match &frame.request {
            RequestView::Ping | RequestView::Hello { .. } => true,
            RequestView::UpstreamRelay { payload, .. } => payload.get(8..10).is_some_and(|op| {
                crate::upstream::is_pure_read_opcode(u16::from_le_bytes([op[0], op[1]]))
            }),
            _ => false,
        };
        let result = handle_request(
            &shared,
            job_id,
            negotiated_version,
            req_id,
            frame.request,
            max_frame_bytes,
            &mut tx_buf,
            &mut delivery_id_scratch,
        );

        let error = match result {
            Err(err) => Some(err),
            Ok(len) if len <= max_frame_bytes => None,
            Ok(len) if pure_read => Some(WorkerDataError::MessageTooLarge {
                len,
                max: max_frame_bytes,
            }),
            Ok(len) => Some(WorkerDataError::UpstreamOutcomeUnknown(format!(
                "executed request's {len}-byte reply exceeds frame limit {max_frame_bytes}"
            ))),
        };
        if let Some(err) = error {
            let (code, msg) = err.to_wire();
            if encode_error_fitting_frame(
                &mut tx_buf,
                negotiated_version,
                req_id,
                code,
                &msg,
                max_frame_bytes,
            )
            .is_err()
            {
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
    // Attempt an immediate non-blocking send first so an already-completed in-flight request
    // delivers its reply cleanly even if `shutdown` was signaled concurrently.
    match endpoint.try_send(msg) {
        Ok(()) => return Ok(()),
        Err(RingError::Full) => {}
        Err(err) => return Err(err),
    }

    let deadline = Instant::now().checked_add(max_wait);
    loop {
        if shutdown.load(Ordering::Acquire) {
            return Err(RingError::Closed);
        }
        let step = match deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    return Err(RingError::TimedOut);
                }
                dl.duration_since(now).min(poll_interval)
            }
            None => poll_interval,
        };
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
    job_id: JobId,
    version: u16,
    req_id: u64,
    req: RequestView<'_>,
    max_frame_bytes: usize,
    tx_buf: &mut Vec<u8>,
    delivery_id_scratch: &mut Vec<u64>,
) -> Result<usize, WorkerDataError> {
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
            for item in items {
                crate::shm_ring::check_append_size(item.len(), max_frame_bytes)?;
            }
            let (first_seq, last_seq, tail_seq) = ring.append_batch_slices(items);
            encode_ring_appended_into(tx_buf, version, req_id, first_seq, last_seq, tail_seq)
        }
        RequestView::RingFetch {
            ring_id,
            reader_id,
            from_seq,
            max_items,
            max_bytes,
        } => {
            let ring = shared.get_ring(ring_id)?;
            ring.fetch_from_into_rvdr_frame(
                tx_buf,
                version,
                req_id,
                job_id,
                reader_id,
                from_seq,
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
            match ring.seek_scoped(job_id, reader_id, target) {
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
            if visibility_timeout_ms > MAX_VISIBILITY_TIMEOUT_MS {
                return Err(WorkerDataError::InvalidRequest(format!(
                    "visibility timeout {visibility_timeout_ms}ms exceeds maximum {MAX_VISIBILITY_TIMEOUT_MS}ms"
                )));
            }
            let queue = shared.get_queue(queue_id)?;
            let vis = if visibility_timeout_ms == 0 {
                None
            } else {
                Some(Duration::from_millis(visibility_timeout_ms))
            };
            let items = queue.get_capped_at(
                consumer_id,
                max_items as usize,
                max_frame_bytes.min(crate::upstream::MAX_RVDT_FRAME_LEN + RVDR_HEADER_LEN),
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
            let reply = relay.forward(job_id, object_id, payload)?;
            let len = RVDR_HEADER_LEN + 4 + reply.len();
            if len > max_frame_bytes {
                // Report the required length without copying an undeliverable service reply.
                return Ok(len);
            }
            encode_upstream_reply_into(tx_buf, version, req_id, &reply)
        }
    }?;
    Ok(tx_buf.len())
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

/// Validated mTLS 1.3 CLI configuration for upstream `rvisor-infra-data` connections.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataRelayTlsCliConfig {
    pub cert_path: PathBuf,
    pub key_path: PathBuf,
    pub trust_bundle_path: PathBuf,
    pub trust_domain: String,
    pub region: String,
    pub shard: String,
    pub server_name: String,
    pub reload_interval_ms: u64,
}

/// Validated CLI arguments for [`run_data_relay_main`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataRelayCliArgs {
    pub listen_path: PathBuf,
    pub ring_capacity: u32,
    pub max_msg_len: u32,
    pub spin_iters: u32,
    pub spin_policy: SpinPolicy,
    pub default_ring_capacity: u32,
    pub default_queue_capacity: u32,
    pub visibility_timeout_ms: u64,
    pub exit_after_ms: Option<u64>,
    pub data_endpoints: Vec<UpstreamEndpoint>,
    pub tls: Option<DataRelayTlsCliConfig>,
}

/// Result of parsing `rvisor-worker-data` CLI arguments via [`parse_cli_args`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum CliParseOutcome {
    Help,
    Version,
    Run(Box<DataRelayCliArgs>),
}

/// Parses and fail-closed validates CLI arguments for `rvisor-worker-data`.
///
/// Supports both `--flag value` and `--flag=value` forms.
pub fn parse_cli_args(args: &[String]) -> Result<CliParseOutcome, WorkerDataError> {
    let mut listen_path: Option<PathBuf> = None;
    let mut ring_capacity: u32 = DEFAULT_DATA_RING_CAPACITY;
    let mut max_msg_len: u32 = DEFAULT_DATA_MAX_MSG_LEN;
    let mut spin_iters: u32 = DEFAULT_DATA_SPIN_ITERS;
    let mut spin_policy: SpinPolicy = SpinPolicy::Duration(DEFAULT_DATA_SPIN_BUDGET);
    let mut default_ring_capacity: u32 = 65_536;
    let mut default_queue_capacity: u32 = 65_536;
    let mut visibility_timeout_ms: u64 = 30_000;
    let mut exit_after_ms: Option<u64> = None;
    let mut data_addr_specs: Vec<String> = Vec::new();

    let mut tls_cert: Option<String> = None;
    let mut tls_key: Option<String> = None;
    let mut tls_trust_bundle: Option<String> = None;
    let mut tls_trust_domain: Option<String> = None;
    let mut tls_region: Option<String> = None;
    let mut tls_shard: Option<String> = None;
    let mut tls_server_name: Option<String> = None;
    let mut tls_reload_interval_ms: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        let arg = args[i].as_str();
        if matches!(arg, "-h" | "--help") {
            return Ok(CliParseOutcome::Help);
        }
        if matches!(arg, "-V" | "--version") {
            return Ok(CliParseOutcome::Version);
        }

        let (flag, inline_val) = match arg.split_once('=') {
            Some((f, v)) => (f, Some(v)),
            None => (arg, None),
        };

        match flag {
            "--listen" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                listen_path = Some(parse_unix_listen_addr(&raw)?);
            }
            "--socket" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                if raw.is_empty() {
                    return Err(WorkerDataError::InvalidConfig(
                        "--socket path must not be empty".into(),
                    ));
                }
                listen_path = Some(PathBuf::from(raw));
            }
            "--ring-capacity" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --ring-capacity {raw:?}: {e}"))
                })?;
            }
            "--max-msg-len" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                max_msg_len = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --max-msg-len {raw:?}: {e}"))
                })?;
            }
            "--spin-iters" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                spin_iters = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --spin-iters {raw:?}: {e}"))
                })?;
                spin_policy = SpinPolicy::Iters(spin_iters);
            }
            "--default-ring-entries" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                default_ring_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-ring-entries {raw:?}: {e}"
                    ))
                })?;
            }
            "--default-queue-entries" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                default_queue_capacity = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --default-queue-entries {raw:?}: {e}"
                    ))
                })?;
            }
            "--visibility-timeout-ms" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                visibility_timeout_ms = raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --visibility-timeout-ms {raw:?}: {e}"
                    ))
                })?;
            }
            "--exit-after-ms" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                exit_after_ms = Some(raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!("invalid --exit-after-ms {raw:?}: {e}"))
                })?);
            }
            "--data-addr" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                data_addr_specs.push(raw);
            }
            "--tls-cert" => {
                tls_cert = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-key" => {
                tls_key = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-trust-bundle" => {
                tls_trust_bundle = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-trust-domain" => {
                tls_trust_domain = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-region" => {
                tls_region = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-shard" => {
                tls_shard = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-server-name" => {
                tls_server_name = Some(take_flag_value(args, &mut i, flag, inline_val)?);
            }
            "--tls-reload-interval-ms" => {
                let raw = take_flag_value(args, &mut i, flag, inline_val)?;
                tls_reload_interval_ms = Some(raw.parse().map_err(|e| {
                    WorkerDataError::InvalidConfig(format!(
                        "invalid --tls-reload-interval-ms {raw:?}: {e}"
                    ))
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

    let data_endpoints = if data_addr_specs.is_empty() {
        Vec::new()
    } else {
        parse_endpoint_list(&data_addr_specs)?
    };

    let any_tls_flag = tls_cert.is_some()
        || tls_key.is_some()
        || tls_trust_bundle.is_some()
        || tls_trust_domain.is_some()
        || tls_region.is_some()
        || tls_shard.is_some()
        || tls_server_name.is_some()
        || tls_reload_interval_ms.is_some();

    let tls = if any_tls_flag {
        if data_endpoints.is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-* flags require at least one --data-addr TCP endpoint".into(),
            ));
        }
        if data_endpoints
            .iter()
            .any(|ep| matches!(ep, UpstreamEndpoint::Unix(_)))
        {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-* flags cannot be used with unix:// --data-addr endpoints".into(),
            ));
        }

        let cert = tls_cert.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-cert (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let key = tls_key.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-key (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let trust_bundle = tls_trust_bundle.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-trust-bundle (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let trust_domain = tls_trust_domain.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-trust-domain (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;
        let region = tls_region.ok_or_else(|| {
            WorkerDataError::InvalidConfig(
                "incomplete mTLS configuration: missing --tls-region (requires --tls-cert, --tls-key, --tls-trust-bundle, --tls-trust-domain, --tls-region)".into(),
            )
        })?;

        if cert.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-cert path must not be empty".into(),
            ));
        }
        if key.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-key path must not be empty".into(),
            ));
        }
        if trust_bundle.trim().is_empty() {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-trust-bundle path must not be empty".into(),
            ));
        }
        if trust_domain.trim().is_empty() || trust_domain.trim() != trust_domain {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-trust-domain must be non-empty without leading or trailing whitespace"
                    .into(),
            ));
        }
        if region.trim().is_empty() || region.trim() != region {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-region must be non-empty without leading or trailing whitespace".into(),
            ));
        }

        let shard = tls_shard.unwrap_or_else(|| DEFAULT_DATA_SVID_SHARD.to_owned());
        if shard.trim().is_empty() || shard.trim() != shard {
            return Err(WorkerDataError::InvalidConfig(
                "--tls-shard must be non-empty without leading or trailing whitespace".into(),
            ));
        }

        let server_name =
            tls_server_name.unwrap_or_else(|| DEFAULT_DATA_TLS_SERVER_NAME.to_owned());
        let _ = parse_server_name(&server_name)?;

        Some(DataRelayTlsCliConfig {
            cert_path: PathBuf::from(cert),
            key_path: PathBuf::from(key),
            trust_bundle_path: PathBuf::from(trust_bundle),
            trust_domain,
            region,
            shard,
            server_name,
            reload_interval_ms: tls_reload_interval_ms.unwrap_or(DEFAULT_SVID_RELOAD_INTERVAL_MS),
        })
    } else {
        None
    };

    Ok(CliParseOutcome::Run(Box::new(DataRelayCliArgs {
        listen_path,
        ring_capacity,
        max_msg_len,
        spin_iters,
        spin_policy,
        default_ring_capacity,
        default_queue_capacity,
        visibility_timeout_ms,
        exit_after_ms,
        data_endpoints,
        tls,
    })))
}

/// CLI / worker-personality entry point (`rvisor-worker --personality data` and standalone
/// `rvisor-worker-data`), matching `rvisor_worker_pager::run_pager_main`.
pub fn run_data_relay_main(args: &[String]) -> Result<(), WorkerDataError> {
    let cli = match parse_cli_args(args)? {
        CliParseOutcome::Help => {
            println!(
                "rvisor-worker-data (v{})\n\n\
                 USAGE:\n  \
                 rvisor-worker-data --listen unix://<PATH> [--ring-capacity <BYTES>]\n                     \
                 [--max-msg-len <BYTES>] [--spin-iters <N>]\n                     \
                 [--default-ring-entries <N>] [--default-queue-entries <N>]\n                     \
                 [--visibility-timeout-ms <MS>] [--exit-after-ms <MS>]\n                     \
                 [--data-addr <HOST:PORT[,...]|unix:///PATH>]...\n                     \
                 [--tls-cert <PEM> --tls-key <PEM> --tls-trust-bundle <PEM>\n                      \
                  --tls-trust-domain <DOMAIN> --tls-region <REGION>\n                      \
                  [--tls-shard <SHARD>] [--tls-server-name <SNI>]\n                      \
                  [--tls-reload-interval-ms <MS>]]\n\n\
                 --tls-reload-interval-ms <MS>  SVID PEM hot-reload poll interval in ms (default: {DEFAULT_SVID_RELOAD_INTERVAL_MS}, 0 disables; SIGHUP always reloads)",
                env!("CARGO_PKG_VERSION")
            );
            return Ok(());
        }
        CliParseOutcome::Version => {
            println!("rvisor-worker-data {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        CliParseOutcome::Run(cli) => cli,
    };

    let ring_cfg =
        RingConfig::new(cli.ring_capacity, cli.max_msg_len)?.with_spin_iters(cli.spin_iters);
    let defaults = WorkerDataConfig::default();
    let cfg = WorkerDataConfig {
        ring_config: RingPairConfig::symmetric(ring_cfg),
        ring_spin_policy: cli.spin_policy,
        default_ring_capacity: cli.default_ring_capacity,
        max_ring_capacity: defaults.max_ring_capacity.max(cli.default_ring_capacity),
        default_queue_capacity: cli.default_queue_capacity,
        max_queue_capacity: defaults.max_queue_capacity.max(cli.default_queue_capacity),
        default_visibility_timeout: Duration::from_millis(cli.visibility_timeout_ms),
        ..defaults
    };

    let mut daemon = WorkerDataDaemon::new(cfg)?;
    let mut _tls_reloader = None;
    if !cli.data_endpoints.is_empty() {
        let mut relay = SocketDataUpstreamRelay::new_cluster(cli.data_endpoints)?;
        if let Some(tls) = cli.tls {
            let paths = SvidPemPaths::new(
                &tls.cert_path,
                &tls.key_path,
                &tls.trust_bundle_path,
                &tls.trust_domain,
            );
            let loaded =
                load_svid_from_pem_files(&paths).map_err(|e| map_pem_svid_error(&paths, e))?;
            let reloader = PemSvidReloader::from_loaded(paths, &loaded);
            let client_cfg = build_data_upstream_client_tls(
                Arc::clone(reloader.resolver()),
                reloader.trust_bundle().clone(),
                &tls.trust_domain,
                &tls.region,
                Some(&tls.shard),
            )?;
            let server_name = parse_server_name(&tls.server_name)?;
            relay = relay.with_tls_config(client_cfg, server_name)?;
            let relay = Arc::new(relay);
            _tls_reloader = Some(spawn_tls_reloader(
                reloader,
                Arc::clone(&relay),
                tls.reload_interval_ms,
            )?);
            daemon = daemon.with_upstream_relay(relay);
        } else {
            daemon = daemon.with_upstream_relay(Arc::new(relay));
        }
    }

    let handle = daemon.start_unix(&cli.listen_path)?;

    if let Some(ms) = cli.exit_after_ms {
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
                Ok(0) => break,
                Ok(_) => {}
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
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

fn take_flag_value(
    args: &[String],
    idx: &mut usize,
    flag: &str,
    inline_val: Option<&str>,
) -> Result<String, WorkerDataError> {
    if let Some(v) = inline_val {
        return Ok(v.to_owned());
    }
    *idx += 1;
    args.get(*idx)
        .cloned()
        .ok_or_else(|| WorkerDataError::InvalidConfig(format!("flag {flag} requires a value")))
}
