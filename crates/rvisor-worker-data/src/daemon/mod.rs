//! Worker Data Relay Daemon (`WorkerDataDaemon`), lifecycle handle (`WorkerDataHandle`), and
//! CLI entry point (`run_data_relay_main`).
//!
//! Listens on a Unix domain socket (`--listen unix://<path>`), authenticates peers via
//! `SO_PEERCRED`, passes sealed `rvisor_ring::RingPair` file descriptors via `SCM_RIGHTS`, and
//! serves same-machine bounded Rings and competing multi-reader Queues completely over shared
//! memory with zero TCP/network hops (plus an optional [`UpstreamDataRelay`] hook for forwarding
//! remote data objects).

mod catalog;
mod cli;
mod handle;
mod session;

use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rvisor_protocol::JobId;
use rvisor_ring::{PeerCred, RingPairConfig, SpinPolicy};

use crate::error::WorkerDataError;
use crate::proto::{DEFAULT_DATA_SPIN_BUDGET, default_data_ring_pair_config};
use crate::shm_queue::{
    LocalMultiReaderQueue, LocalQueueSnapshot, MAX_VISIBILITY_TIMEOUT, MAX_VISIBILITY_TIMEOUT_MS,
};
use crate::shm_ring::{LocalRing, LocalRingSnapshot};

use catalog::{DaemonShared, SocketOwner};
use handle::accept_unix_loop;

pub use cli::{
    CliParseOutcome, DataRelayCliArgs, DataRelayTlsCliConfig, parse_cli_args, run_data_relay_main,
};
pub use handle::WorkerDataHandle;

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
    ///
    /// When `None`, connections are still authenticated against the daemon's own effective UID
    /// (same-UID only).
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
            shared: Arc::new(DaemonShared::new(config)),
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
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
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

        Ok(WorkerDataHandle::new(
            self.clone(),
            socket_owner,
            Some(handover_clone),
            Some(listener_thread),
            sessions,
        ))
    }

    /// Start an in-process handle (without binding a Unix socket) that can accept directly attached
    /// [`RingEndpoint`]s and joins all session threads cleanly on `Drop`.
    pub fn start_in_process(&self) -> WorkerDataHandle {
        WorkerDataHandle::new(
            self.clone(),
            None,
            None,
            None,
            Arc::new(Mutex::new(Vec::new())),
        )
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
