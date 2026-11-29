//! Multi-threaded GPU device broker server (`BrokerServer`).
//!
//! Holds host device descriptors, a fixed-address `memfd` shared parameter arena,
//! per-epoch lock-free SHM ioctl rings serviced by a bounded worker thread pool,
//! edge-triggered `epoll` poll latches, and two-phase `Standby`/`CommitActive`/`Detach`
//! upgrade state with automatic last-detach teardown.
//!
//! Contains zero driver ABI knowledge.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};

use rvisor_protocol::JobId;

use crate::arena::SharedArena;
use crate::error::{BrokerError, Result};
use crate::poll::PollMonitor;
use crate::protocol::{
    AttachReply, AttachRole, BrokerFd, BrokerFdInfo, BrokerStateSnapshot, CommitReply,
    DEFAULT_ARENA_BASE, DEFAULT_ARENA_SIZE, DEFAULT_MAX_IOCTL_PARAM_LEN, DEFAULT_WORKER_COUNT,
    FdKind, IoctlResult, Request, Response, TransientMapInfo, TransientMappingId, WardenRole,
    negotiate_version,
};
use crate::ring::{IoctlJobRequest, IoctlRing};
use crate::sys;
use crate::uds::{UdsFrameReader, send_frame};

/// Configuration for [`BrokerServer`].
#[derive(Clone, Debug)]
pub struct BrokerConfig {
    /// Listening Unix domain socket path.
    pub socket_path: PathBuf,
    /// Owning sandbox/job identifier reported by `GetState` (defaults to [`JobId::ZERO`]).
    pub job_id: JobId,
    /// Fixed virtual address at which both broker and wardens map the shared arena.
    pub arena_base: u64,
    /// Size of the shared parameter arena in bytes (page-aligned, `>= 64 KiB`).
    pub arena_size: usize,
    /// Number of threads in the bounded blocking-ioctl worker pool.
    pub workers: usize,
    /// Maximum allowed ioctl parameter block length in bytes (default 1 MiB).
    pub max_ioctl_param_len: u32,
    /// Allowed absolute directory prefixes for `OpenDevice` (default `["/dev"]`).
    pub allowed_prefixes: Vec<PathBuf>,
}

impl BrokerConfig {
    /// Creates a [`BrokerConfig`] with sensible production defaults for `socket_path`.
    pub fn new(socket_path: impl Into<PathBuf>) -> Self {
        Self {
            socket_path: socket_path.into(),
            job_id: JobId::ZERO,
            arena_base: DEFAULT_ARENA_BASE,
            arena_size: DEFAULT_ARENA_SIZE,
            workers: DEFAULT_WORKER_COUNT,
            max_ioctl_param_len: DEFAULT_MAX_IOCTL_PARAM_LEN,
            allowed_prefixes: vec![PathBuf::from("/dev")],
        }
    }
}

/// Pluggable host `ioctl` execution backend.
///
/// Production builds use [`RealIoctlExecutor`], which invokes `libc::ioctl` directly.
/// Tests may supply a custom executor to verify deterministic worker-pool saturation
/// and concurrency invariants without requiring physical GPU hardware.
pub trait IoctlExecutor: Send + Sync + 'static {
    /// Executes an ioctl against `raw_fd` with raw request code `request` and `arg`.
    ///
    /// # Safety
    /// `raw_fd` is guaranteed open for the duration of the call. If `arena_len > 0`,
    /// `arg` points to at least `arena_len` valid bytes inside the live shared arena.
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        arena_len: u32,
    ) -> Result<i32>;
}

/// Default production ioctl executor invoking Linux `libc::ioctl(2)`.
#[derive(Copy, Clone, Debug, Default)]
pub struct RealIoctlExecutor;

impl IoctlExecutor for RealIoctlExecutor {
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        _arena_len: u32,
    ) -> Result<i32> {
        // SAFETY: Propagated from trait contract.
        unsafe { sys::raw_ioctl(raw_fd, request, arg) }
    }
}

/// Handle allowing external callers or signal handlers to stop a running [`BrokerServer`].
#[derive(Clone)]
pub struct BrokerShutdownHandle {
    shutdown: Arc<AtomicBool>,
    wakeup_fd: Arc<OwnedFd>,
}

impl BrokerShutdownHandle {
    /// Requests clean teardown of the broker server.
    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        sys::signal_eventfd(self.wakeup_fd.as_raw_fd());
    }
}

struct TrackedFd {
    fd: OwnedFd,
    kind: FdKind,
    open_flags: u32,
}

impl TrackedFd {
    fn raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

struct TransientMapping {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `TransientMapping` owns an `mmap` range exclusively until unmapped on `Drop`.
unsafe impl Send for TransientMapping {}
// SAFETY: Read-only metadata inspection only; `munmap` runs exclusively under `Drop`.
unsafe impl Sync for TransientMapping {}

impl Drop for TransientMapping {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` came from `sys::mmap_shared` and are unmapped once.
        let _ = unsafe { sys::munmap_region(self.ptr, self.len) };
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
struct ConnId(u64);

struct RoleState {
    has_ever_attached: bool,
    epoch: u64,
    active: Option<ConnId>,
    standby: Option<ConnId>,
    demoted: HashSet<ConnId>,
    active_ring: Option<Arc<IoctlRing>>,
    /// Cloned stream handles used to wake blocking readers during broker shutdown.
    streams: HashMap<ConnId, UnixStream>,
}

impl RoleState {
    fn role_of(&self, id: ConnId) -> Option<WardenRole> {
        if self.active == Some(id) {
            Some(WardenRole::Active)
        } else if self.standby == Some(id) {
            Some(WardenRole::Standby)
        } else if self.demoted.contains(&id) {
            Some(WardenRole::Demoted)
        } else {
            None
        }
    }
}

struct UdsIoctlJob {
    req: IoctlJobRequest,
    version: u16,
    correlation_id: u64,
    writer: Arc<Mutex<UnixStream>>,
}

struct WorkerState {
    active_ring: Option<Arc<IoctlRing>>,
    uds_queue: VecDeque<UdsIoctlJob>,
}

struct WorkerHub {
    state: Mutex<WorkerState>,
    cv: Condvar,
    has_uds_jobs: AtomicBool,
    max_uds_queue: usize,
}

impl WorkerHub {
    fn new(workers: usize) -> Self {
        Self {
            state: Mutex::new(WorkerState {
                active_ring: None,
                uds_queue: VecDeque::new(),
            }),
            cv: Condvar::new(),
            has_uds_jobs: AtomicBool::new(false),
            max_uds_queue: workers.saturating_mul(64).max(64),
        }
    }

    fn set_active_ring(&self, ring: Option<Arc<IoctlRing>>) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = guard.active_ring.take() {
            old.revoke();
        }
        guard.active_ring = ring;
        self.cv.notify_all();
    }

    fn enqueue_uds_job(&self, job: UdsIoctlJob) -> Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.uds_queue.len() >= self.max_uds_queue {
            return Err(BrokerError::Busy);
        }
        guard.uds_queue.push_back(job);
        self.has_uds_jobs.store(true, Ordering::Release);
        if let Some(ring) = &guard.active_ring {
            ring.wake_one_worker();
        }
        self.cv.notify_one();
        Ok(())
    }

    fn pop_uds_job(&self) -> Option<UdsIoctlJob> {
        if !self.has_uds_jobs.load(Ordering::Acquire) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let job = guard.uds_queue.pop_front();
        if guard.uds_queue.is_empty() {
            self.has_uds_jobs.store(false, Ordering::Release);
        }
        job
    }

    fn wake_all(&self) {
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ring) = &guard.active_ring {
            ring.revoke();
        }
        self.cv.notify_all();
    }
}

struct BrokerShared {
    config: BrokerConfig,
    arena: SharedArena,
    fds: RwLock<HashMap<BrokerFd, Arc<TrackedFd>>>,
    mappings: Mutex<HashMap<TransientMappingId, TransientMapping>>,
    next_mapping_id: AtomicU64,
    next_conn_id: AtomicU64,
    roles: Mutex<RoleState>,
    poll: PollMonitor,
    workers: WorkerHub,
    executor: Arc<dyn IoctlExecutor>,
    shutdown: Arc<AtomicBool>,
    shutdown_fd: Arc<OwnedFd>,
}

impl BrokerShared {
    fn trigger_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.workers.wake_all();
        sys::signal_eventfd(self.shutdown_fd.as_raw_fd());
        let streams: Vec<UnixStream> = {
            let guard = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .streams
                .values()
                .filter_map(|s| s.try_clone().ok())
                .collect()
        };
        for s in streams {
            let _ = s.shutdown(Shutdown::Both);
        }
    }

    fn validate_and_canonicalize_path(&self, raw: &str) -> Result<String> {
        if raw.is_empty() || raw.contains('\0') {
            return Err(BrokerError::PathNotAllowed(
                "device path is empty or contains NUL".into(),
            ));
        }
        let path = Path::new(raw);
        if !path.is_absolute() {
            return Err(BrokerError::PathNotAllowed(format!(
                "device path must be absolute: {raw}"
            )));
        }
        if path.components().any(|c| matches!(c, Component::ParentDir)) {
            return Err(BrokerError::PathNotAllowed(format!(
                "device path must not contain '..': {raw}"
            )));
        }
        let lexical_ok = self
            .config
            .allowed_prefixes
            .iter()
            .any(|pref| path.starts_with(pref));
        if !lexical_ok {
            return Err(BrokerError::PathNotAllowed(raw.to_owned()));
        }

        // Canonicalize to prevent symlink escapes while propagating genuine OS errors (e.g., ENOENT).
        let canon = fs::canonicalize(path).map_err(|e| {
            let errno = e.raw_os_error().unwrap_or(libc::ENOENT);
            BrokerError::from_errno(errno, "canonicalize")
        })?;
        let canon_ok = self.config.allowed_prefixes.iter().any(|pref| {
            let canon_pref = fs::canonicalize(pref).unwrap_or_else(|_| pref.clone());
            canon.starts_with(&canon_pref)
        });
        if !canon_ok {
            return Err(BrokerError::PathNotAllowed(raw.to_owned()));
        }

        canon
            .into_os_string()
            .into_string()
            .map_err(|_| BrokerError::PathNotAllowed("non-UTF-8 canonical device path".into()))
    }

    fn open_device(&self, path: &str, flags: u32) -> Result<BrokerFd> {
        let flags_i32 = flags as i32;
        let forbidden = libc::O_CREAT | libc::O_TRUNC | libc::O_EXCL | libc::O_TMPFILE;
        if (flags_i32 & forbidden) != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "disallowed open flags {flags:#x}"
            )));
        }
        let allowed_mask = libc::O_ACCMODE
            | libc::O_NONBLOCK
            | libc::O_NOCTTY
            | libc::O_SYNC
            | libc::O_DSYNC
            | libc::O_CLOEXEC;
        if (flags_i32 & !allowed_mask) != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "unsupported open flags {flags:#x}"
            )));
        }

        let canon = self.validate_and_canonicalize_path(path)?;
        let owned = sys::open_cloexec(&canon, flags_i32)?;
        let bfd = BrokerFd(owned.as_raw_fd() as u32);
        let tracked = Arc::new(TrackedFd {
            fd: owned,
            kind: FdKind::Device,
            open_flags: flags,
        });
        let mut table = self.fds.write().unwrap_or_else(|e| e.into_inner());
        table.insert(bfd, tracked);
        Ok(bfd)
    }

    fn import_fd(&self, fd: OwnedFd, flags: u32) -> Result<BrokerFd> {
        let bfd = BrokerFd(fd.as_raw_fd() as u32);
        let tracked = Arc::new(TrackedFd {
            fd,
            kind: FdKind::Imported,
            open_flags: flags,
        });
        let mut table = self.fds.write().unwrap_or_else(|e| e.into_inner());
        table.insert(bfd, tracked);
        Ok(bfd)
    }

    fn get_fd(&self, fd: BrokerFd) -> Result<Arc<TrackedFd>> {
        let table = self.fds.read().unwrap_or_else(|e| e.into_inner());
        table.get(&fd).cloned().ok_or(BrokerError::InvalidFd(fd.0))
    }

    fn close_fd(&self, fd: BrokerFd) -> Result<()> {
        let tracked = {
            let mut table = self.fds.write().unwrap_or_else(|e| e.into_inner());
            table.remove(&fd).ok_or(BrokerError::InvalidFd(fd.0))?
        };
        self.poll.remove(fd, tracked.raw_fd());
        drop(tracked);
        Ok(())
    }

    fn map_transient(
        &self,
        fd: BrokerFd,
        offset: u64,
        len: u64,
        prot: u32,
    ) -> Result<TransientMapInfo> {
        let allowed_prot = (libc::PROT_READ | libc::PROT_WRITE) as u32;
        if prot == 0 || (prot & !allowed_prot) != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "invalid transient map prot {prot:#x} (only PROT_READ|PROT_WRITE permitted)"
            )));
        }
        let page = sys::page_size() as u64;
        if !offset.is_multiple_of(page) {
            return Err(BrokerError::InvalidArgument(format!(
                "transient map offset {offset} is not page-aligned ({page})"
            )));
        }
        if len == 0 {
            return Err(BrokerError::InvalidArgument(
                "transient map length must be non-zero".into(),
            ));
        }
        let len_usize = usize::try_from(len).map_err(|_| {
            BrokerError::InvalidArgument("transient map length overflows usize".into())
        })?;
        let tracked = self.get_fd(fd)?;
        let ptr = sys::mmap_shared(tracked.raw_fd(), offset, len_usize, prot as i32)?;
        let mapping_id = TransientMappingId(self.next_mapping_id.fetch_add(1, Ordering::Relaxed));
        let broker_va = ptr as usize as u64;
        let mut mappings = self.mappings.lock().unwrap_or_else(|e| e.into_inner());
        mappings.insert(
            mapping_id,
            TransientMapping {
                ptr,
                len: len_usize,
            },
        );
        Ok(TransientMapInfo {
            mapping_id,
            broker_va,
            len,
        })
    }

    fn unmap_transient(&self, mapping_id: TransientMappingId) -> Result<()> {
        let mut mappings = self.mappings.lock().unwrap_or_else(|e| e.into_inner());
        let removed = mappings
            .remove(&mapping_id)
            .ok_or(BrokerError::MappingNotFound(mapping_id.0))?;
        drop(mappings);
        drop(removed);
        Ok(())
    }

    fn arm_poll(&self, fd: BrokerFd, events: u32) -> Result<()> {
        let tracked = self.get_fd(fd)?;
        self.poll.arm(fd, tracked.raw_fd(), events)
    }

    fn take_poll_latch(&self, fd: BrokerFd) -> Result<crate::protocol::PollLatchResult> {
        let tracked = self.get_fd(fd)?;
        self.poll.take_latch(fd, tracked.raw_fd())
    }

    fn execute_ioctl(&self, req: IoctlJobRequest) -> Result<IoctlResult> {
        if req.flags != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "non-zero ioctl flags {:#x}",
                req.flags
            )));
        }
        if req.arena_len > self.config.max_ioctl_param_len {
            return Err(BrokerError::ParamTooLarge {
                len: req.arena_len,
                max: self.config.max_ioctl_param_len,
            });
        }

        let arg_ptr = if req.arena_len > 0 {
            let off = self
                .arena
                .validate_range(req.arena_offset, u64::from(req.arena_len))?;
            // SAFETY: `off + req.arena_len <= self.arena.size()` was just verified.
            unsafe { self.arena.as_ptr().add(off) }.cast::<libc::c_void>()
        } else {
            // Zero-length ioctls pass `arena_offset` directly as a scalar argument (e.g., 0 or int).
            req.arena_offset as usize as *mut libc::c_void
        };

        // Hold `Arc<TrackedFd>` across `ioctl` so the OS FD cannot be closed/reused in flight.
        let tracked = self.get_fd(req.fd)?;
        // SAFETY: `tracked` keeps `raw_fd` open; `arg_ptr` is validated within the live arena
        // whenever `req.arena_len > 0`.
        let ret = unsafe {
            self.executor
                .execute(tracked.raw_fd(), req.request, arg_ptr, req.arena_len)?
        };
        Ok(IoctlResult { ret })
    }

    fn snapshot_state(&self, conn_id: ConnId, negotiated_version: u16) -> BrokerStateSnapshot {
        let (epoch, has_active, has_standby, your_role) = {
            let roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            (
                roles.epoch,
                roles.active.is_some(),
                roles.standby.is_some(),
                roles.role_of(conn_id).unwrap_or(WardenRole::Demoted),
            )
        };
        let transient_mapping_count = {
            let mappings = self.mappings.lock().unwrap_or_else(|e| e.into_inner());
            mappings.len() as u32
        };
        let mut fds = {
            let table = self.fds.read().unwrap_or_else(|e| e.into_inner());
            table
                .iter()
                .map(|(&bfd, tracked)| {
                    let (poll_armed_events, poll_latched_events) = self.poll.peek(bfd);
                    BrokerFdInfo {
                        fd: bfd,
                        kind: tracked.kind,
                        open_flags: tracked.open_flags,
                        poll_armed_events,
                        poll_latched_events,
                    }
                })
                .collect::<Vec<_>>()
        };
        fds.sort_by_key(|info| info.fd);

        BrokerStateSnapshot {
            protocol_version: negotiated_version,
            job_id: self.config.job_id,
            epoch,
            arena_base: self.arena.base(),
            arena_size: self.arena.size() as u64,
            max_ioctl_param_len: self.config.max_ioctl_param_len,
            worker_count: self.config.workers as u32,
            has_active,
            has_standby,
            your_role,
            transient_mapping_count,
            fds,
        }
    }

    fn detach_connection(&self, conn_id: ConnId) {
        let should_teardown = {
            let mut roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            roles.streams.remove(&conn_id);
            if roles.active == Some(conn_id) {
                roles.active = None;
                if let Some(old_ring) = roles.active_ring.take() {
                    old_ring.revoke();
                }
                self.workers.set_active_ring(None);
            }
            if roles.standby == Some(conn_id) {
                roles.standby = None;
            }
            roles.demoted.remove(&conn_id);
            roles.has_ever_attached && roles.active.is_none() && roles.standby.is_none()
        };

        if should_teardown {
            self.trigger_shutdown();
        }
    }
}

/// Long-lived per-sandbox GPU device broker server.
pub struct BrokerServer {
    listener: UnixListener,
    shared: Arc<BrokerShared>,
    worker_handles: Vec<JoinHandle<()>>,
}

impl BrokerServer {
    /// Creates the shared parameter arena, binds the listening Unix socket, and starts the
    /// bounded ioctl worker pool and poll monitor using [`RealIoctlExecutor`].
    pub fn bind(config: BrokerConfig) -> Result<Self> {
        Self::bind_with_executor(config, Arc::new(RealIoctlExecutor))
    }

    /// Binds a [`BrokerServer`] using a custom [`IoctlExecutor`] (primarily for tests).
    pub fn bind_with_executor(
        config: BrokerConfig,
        executor: Arc<dyn IoctlExecutor>,
    ) -> Result<Self> {
        if config.workers == 0 {
            return Err(BrokerError::InvalidArgument(
                "broker requires at least 1 worker thread".into(),
            ));
        }
        if config.max_ioctl_param_len == 0 {
            return Err(BrokerError::InvalidArgument(
                "max_ioctl_param_len must be non-zero".into(),
            ));
        }

        let arena = SharedArena::create(config.arena_base, config.arena_size)?;
        let poll = PollMonitor::start()?;
        let shutdown_fd = Arc::new(sys::create_eventfd()?);
        let shutdown = Arc::new(AtomicBool::new(false));

        let listener = UnixListener::bind(&config.socket_path).map_err(|e| {
            let errno = e.raw_os_error().unwrap_or(libc::EIO);
            BrokerError::from_errno(errno, "UnixListener::bind")
        })?;
        listener.set_nonblocking(true)?;

        let workers = WorkerHub::new(config.workers);
        let shared = Arc::new(BrokerShared {
            config,
            arena,
            fds: RwLock::new(HashMap::new()),
            mappings: Mutex::new(HashMap::new()),
            next_mapping_id: AtomicU64::new(1),
            next_conn_id: AtomicU64::new(1),
            roles: Mutex::new(RoleState {
                has_ever_attached: false,
                epoch: 0,
                active: None,
                standby: None,
                demoted: HashSet::new(),
                active_ring: None,
                streams: HashMap::new(),
            }),
            poll,
            workers,
            executor,
            shutdown,
            shutdown_fd,
        });

        let mut worker_handles = Vec::with_capacity(shared.config.workers);
        for idx in 0..shared.config.workers {
            let s = Arc::clone(&shared);
            let h = thread::Builder::new()
                .name(format!("gpuio-worker-{idx}"))
                .spawn(move || ioctl_worker_loop(&s))
                .map_err(|e| BrokerError::Internal(format!("failed to spawn worker: {e}")))?;
            worker_handles.push(h);
        }

        Ok(Self {
            listener,
            shared,
            worker_handles,
        })
    }

    /// Returns the listening socket path.
    pub fn socket_path(&self) -> &Path {
        &self.shared.config.socket_path
    }

    /// Returns the fixed shared parameter arena base virtual address.
    pub fn arena_base(&self) -> u64 {
        self.shared.arena.base()
    }

    /// Returns the shared parameter arena size in bytes.
    pub fn arena_size(&self) -> usize {
        self.shared.arena.size()
    }

    /// Returns a handle that can trigger clean server shutdown from another thread.
    pub fn shutdown_handle(&self) -> BrokerShutdownHandle {
        BrokerShutdownHandle {
            shutdown: Arc::clone(&self.shared.shutdown),
            wakeup_fd: Arc::clone(&self.shared.shutdown_fd),
        }
    }

    /// Runs the broker accept loop until last-detach teardown or explicit shutdown.
    ///
    /// Joins all worker and connection threads, unmaps transient mappings, closes all
    /// host file descriptors, and removes the listening socket file before returning.
    pub fn run(mut self) -> Result<()> {
        let mut conn_handles: Vec<JoinHandle<()>> = Vec::new();
        let listener_raw = self.listener.as_raw_fd();
        let shutdown_raw = self.shared.shutdown_fd.as_raw_fd();

        while !self.shared.shutdown.load(Ordering::Acquire) {
            let (rev_listen, _) = match sys::poll_two(listener_raw, shutdown_raw) {
                Ok(r) => r,
                Err(_) => break,
            };
            if self.shared.shutdown.load(Ordering::Acquire) {
                break;
            }
            if (rev_listen & libc::POLLIN) != 0 {
                loop {
                    match self.listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let shared = Arc::clone(&self.shared);
                            let conn_id =
                                ConnId(shared.next_conn_id.fetch_add(1, Ordering::Relaxed));
                            if let Ok(h) = thread::Builder::new()
                                .name(format!("gpuio-conn-{}", conn_id.0))
                                .spawn(move || handle_connection(shared, conn_id, stream))
                            {
                                conn_handles.push(h);
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
            }
            // Reap finished connection threads to avoid unbounded handle growth across upgrades.
            conn_handles.retain(|h| !h.is_finished());
        }

        // Teardown sequence: close active ring & streams, join workers and connection handlers,
        // release transient mappings & host FDs, unlink socket file.
        self.shared.trigger_shutdown();
        for h in self.worker_handles.drain(..) {
            let _ = h.join();
        }
        for h in conn_handles {
            let _ = h.join();
        }
        {
            let mut mappings = self
                .shared
                .mappings
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            mappings.clear();
        }
        {
            let mut fds = self.shared.fds.write().unwrap_or_else(|e| e.into_inner());
            for (&bfd, tracked) in fds.iter() {
                self.shared.poll.remove(bfd, tracked.raw_fd());
            }
            fds.clear();
        }
        let _ = fs::remove_file(&self.shared.config.socket_path);
        Ok(())
    }
}

impl Drop for BrokerServer {
    fn drop(&mut self) {
        // Ensure clean shutdown if dropped without calling `run()`.
        if !self.worker_handles.is_empty() {
            self.shared.trigger_shutdown();
            for h in self.worker_handles.drain(..) {
                let _ = h.join();
            }
            let _ = fs::remove_file(&self.shared.config.socket_path);
        }
    }
}

fn ioctl_worker_loop(shared: &BrokerShared) {
    while !shared.shutdown.load(Ordering::Acquire) {
        // 1. Drain any UDS-fallback ioctl job first.
        if let Some(uds_job) = shared.workers.pop_uds_job() {
            let result = shared.execute_ioctl(uds_job.req);
            let resp = match result {
                Ok(res) => Response::Ioctl(res),
                Err(err) => Response::from_error(&err),
            };
            if let Ok((hdr, payload)) = resp.encode(uds_job.version, uds_job.correlation_id, 0) {
                let w = uds_job.writer.lock().unwrap_or_else(|e| e.into_inner());
                let _ = send_frame(w.as_raw_fd(), &hdr, &payload, &[]);
            }
            continue;
        }

        // 2. Grab current active SHM ring (if an Active warden is attached).
        let ring = {
            let mut guard = shared
                .workers
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            loop {
                if shared.shutdown.load(Ordering::Acquire) {
                    return;
                }
                if !guard.uds_queue.is_empty() {
                    break None;
                }
                if let Some(r) = &guard.active_ring
                    && !r.is_revoked()
                {
                    break Some(Arc::clone(r));
                }
                guard = shared
                    .workers
                    .cv
                    .wait(guard)
                    .unwrap_or_else(|e| e.into_inner());
            }
        };

        let Some(ring) = ring else {
            continue;
        };

        // 3. Service lock-free SHM ring slots directly until revoked or UDS job arrives.
        while !shared.shutdown.load(Ordering::Acquire) && !ring.is_revoked() {
            if shared.workers.has_uds_jobs.load(Ordering::Acquire) {
                break;
            }
            if let Some(job) = ring.try_claim() {
                let res = shared.execute_ioctl(job.request());
                job.complete(res);
                continue;
            }
            ring.wait_for_work(|| {
                shared.shutdown.load(Ordering::Acquire)
                    || shared.workers.has_uds_jobs.load(Ordering::Acquire)
            });
        }
    }
}

fn send_reply(
    writer: &Mutex<UnixStream>,
    version: u16,
    correlation_id: u64,
    resp: &Response,
    fds: &[RawFd],
) -> Result<()> {
    let (hdr, payload) = resp.encode(version, correlation_id, fds.len())?;
    let guard = writer.lock().unwrap_or_else(|e| e.into_inner());
    send_frame(guard.as_raw_fd(), &hdr, &payload, fds)
}

fn handle_connection(shared: Arc<BrokerShared>, conn_id: ConnId, stream: UnixStream) {
    let reader_fd = stream.as_raw_fd();
    let stream_for_shutdown = match stream.try_clone() {
        Ok(s) => s,
        Err(_) => return,
    };
    let writer = Arc::new(Mutex::new(stream));
    let mut reader = UdsFrameReader::new(reader_fd);

    // Step 1: First message MUST be `Attach` (Active or Standby) with version negotiation.
    let (hdr, payload, _fds) = match reader.recv_frame() {
        Ok(frame) => frame,
        Err(_) => return,
    };
    let req = match Request::decode(&hdr, &payload) {
        Ok(r) => r,
        Err(err) => {
            let _ = send_reply(
                &writer,
                crate::protocol::PROTOCOL_VERSION,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    };

    let negotiated_version = match req {
        Request::Attach {
            role,
            min_version,
            max_version,
        } => {
            let Some(ver) = negotiate_version(min_version, max_version) else {
                let err = BrokerError::UnsupportedVersion {
                    client_min: min_version,
                    client_max: max_version,
                    server_min: crate::protocol::MIN_SUPPORTED_PROTOCOL_VERSION,
                    server_max: crate::protocol::PROTOCOL_VERSION,
                };
                let _ = send_reply(
                    &writer,
                    crate::protocol::PROTOCOL_VERSION,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                );
                return;
            };

            let attach_res: Result<(AttachReply, Option<Arc<IoctlRing>>)> = (|| {
                let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                match role {
                    AttachRole::Active => {
                        if roles.active.is_some() {
                            return Err(BrokerError::AlreadyActive);
                        }
                        let ring = Arc::new(IoctlRing::create()?);
                        roles.has_ever_attached = true;
                        roles.epoch += 1;
                        roles.active = Some(conn_id);
                        roles.active_ring = Some(Arc::clone(&ring));
                        roles.streams.insert(conn_id, stream_for_shutdown);
                        let reply = AttachReply {
                            negotiated_version: ver,
                            epoch: roles.epoch,
                            role: WardenRole::Active,
                            arena_base: shared.arena.base(),
                            arena_size: shared.arena.size() as u64,
                            max_ioctl_param_len: shared.config.max_ioctl_param_len,
                            has_ring: true,
                        };
                        Ok((reply, Some(ring)))
                    }
                    AttachRole::Standby => {
                        if roles.standby.is_some() {
                            return Err(BrokerError::StandbyAlreadyAttached);
                        }
                        roles.has_ever_attached = true;
                        roles.standby = Some(conn_id);
                        roles.streams.insert(conn_id, stream_for_shutdown);
                        let reply = AttachReply {
                            negotiated_version: ver,
                            epoch: roles.epoch,
                            role: WardenRole::Standby,
                            arena_base: shared.arena.base(),
                            arena_size: shared.arena.size() as u64,
                            max_ioctl_param_len: shared.config.max_ioctl_param_len,
                            has_ring: false,
                        };
                        Ok((reply, None))
                    }
                }
            })();

            match attach_res {
                Ok((reply, maybe_ring)) => {
                    if let Some(ring) = &maybe_ring {
                        shared.workers.set_active_ring(Some(Arc::clone(ring)));
                    }
                    let arena_raw = shared.arena.fd().as_raw_fd();
                    let send_res = if let Some(ring) = &maybe_ring {
                        send_reply(
                            &writer,
                            ver,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw, ring.fd().as_raw_fd()],
                        )
                    } else {
                        send_reply(
                            &writer,
                            ver,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw],
                        )
                    };
                    if send_res.is_err() {
                        shared.detach_connection(conn_id);
                        return;
                    }
                    ver
                }
                Err(err) => {
                    let _ = send_reply(
                        &writer,
                        ver,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    );
                    return;
                }
            }
        }
        _ => {
            let err = BrokerError::Protocol("first request must be Attach".into());
            let _ = send_reply(
                &writer,
                crate::protocol::PROTOCOL_VERSION,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    };

    // Step 2: Main control loop for this attached warden connection.
    loop {
        let (hdr, payload, mut fds) = match reader.recv_frame() {
            Ok(frame) => frame,
            Err(_) => break,
        };
        if hdr.version != negotiated_version {
            let err = BrokerError::Protocol(format!(
                "frame version {} does not match negotiated version {negotiated_version}",
                hdr.version
            ));
            let _ = send_reply(
                &writer,
                negotiated_version,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            break;
        }

        let req = match Request::decode(&hdr, &payload) {
            Ok(r) => r,
            Err(err) => {
                let _ = send_reply(
                    &writer,
                    negotiated_version,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                );
                break;
            }
        };

        let cur_role = {
            let roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
            roles.role_of(conn_id)
        };
        let Some(role) = cur_role else {
            break;
        };

        let require_active = |r: WardenRole| -> Result<()> {
            match r {
                WardenRole::Active => Ok(()),
                WardenRole::Standby => Err(BrokerError::StandbyRestricted),
                WardenRole::Demoted => Err(BrokerError::NotActive),
            }
        };

        match req {
            Request::Attach { .. } => {
                let err = BrokerError::Protocol("connection already attached".into());
                let _ = send_reply(
                    &writer,
                    negotiated_version,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                );
            }
            Request::Ping { nonce } => {
                let epoch = shared.roles.lock().unwrap_or_else(|e| e.into_inner()).epoch;
                if send_reply(
                    &writer,
                    negotiated_version,
                    hdr.correlation_id,
                    &Response::Pong { nonce, epoch },
                    &[],
                )
                .is_err()
                {
                    break;
                }
            }
            Request::GetState => {
                let snap = shared.snapshot_state(conn_id, negotiated_version);
                if send_reply(
                    &writer,
                    negotiated_version,
                    hdr.correlation_id,
                    &Response::State(snap),
                    &[],
                )
                .is_err()
                {
                    break;
                }
            }
            Request::Detach => {
                let _ = send_reply(
                    &writer,
                    negotiated_version,
                    hdr.correlation_id,
                    &Response::Ok,
                    &[],
                );
                break;
            }
            Request::CommitActive => {
                let res: Result<(CommitReply, Arc<IoctlRing>)> = (|| {
                    let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                    if roles.standby != Some(conn_id) {
                        return Err(BrokerError::NotStandby);
                    }
                    let new_ring = Arc::new(IoctlRing::create()?);
                    if let Some(old_active) = roles.active.take() {
                        roles.demoted.insert(old_active);
                    }
                    if let Some(old_ring) = roles.active_ring.take() {
                        old_ring.revoke();
                    }
                    roles.standby = None;
                    roles.active = Some(conn_id);
                    roles.epoch += 1;
                    roles.active_ring = Some(Arc::clone(&new_ring));
                    Ok((
                        CommitReply {
                            epoch: roles.epoch,
                            has_ring: true,
                        },
                        new_ring,
                    ))
                })();

                match res {
                    Ok((reply, new_ring)) => {
                        shared.workers.set_active_ring(Some(Arc::clone(&new_ring)));
                        if send_reply(
                            &writer,
                            negotiated_version,
                            hdr.correlation_id,
                            &Response::Commit(reply),
                            &[new_ring.fd().as_raw_fd()],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if send_reply(
                            &writer,
                            negotiated_version,
                            hdr.correlation_id,
                            &Response::from_error(&err),
                            &[],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Request::OpenDevice { path, flags } => {
                let resp =
                    match require_active(role).and_then(|()| shared.open_device(&path, flags)) {
                        Ok(fd) => Response::Fd(fd),
                        Err(err) => Response::from_error(&err),
                    };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::CloseFd { fd } => {
                let resp = match require_active(role).and_then(|()| shared.close_fd(fd)) {
                    Ok(()) => Response::Ok,
                    Err(err) => Response::from_error(&err),
                };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::Ioctl {
                fd,
                request,
                arena_offset,
                arena_len,
                flags,
            } => {
                if let Err(err) = require_active(role) {
                    if send_reply(
                        &writer,
                        negotiated_version,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    )
                    .is_err()
                    {
                        break;
                    }
                    continue;
                }
                let job = UdsIoctlJob {
                    req: IoctlJobRequest {
                        fd,
                        request,
                        arena_offset,
                        arena_len,
                        flags,
                    },
                    version: negotiated_version,
                    correlation_id: hdr.correlation_id,
                    writer: Arc::clone(&writer),
                };
                if let Err(err) = shared.workers.enqueue_uds_job(job)
                    && send_reply(
                        &writer,
                        negotiated_version,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    )
                    .is_err()
                {
                    break;
                }
            }
            Request::ImportFd { flags } => {
                let resp = match require_active(role).and_then(|()| {
                    let fd = fds.pop().ok_or_else(|| {
                        BrokerError::InvalidArgument(
                            "ImportFd missing attached SCM_RIGHTS fd".into(),
                        )
                    })?;
                    shared.import_fd(fd, flags)
                }) {
                    Ok(bfd) => Response::Fd(bfd),
                    Err(err) => Response::from_error(&err),
                };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::ExportFd { fd } => {
                // Allowed for Active and Standby (read-only inspection); rejected for Demoted.
                let allowed = match role {
                    WardenRole::Active | WardenRole::Standby => Ok(()),
                    WardenRole::Demoted => Err(BrokerError::NotActive),
                };
                match allowed.and_then(|()| shared.get_fd(fd)) {
                    Ok(tracked) => {
                        if send_reply(
                            &writer,
                            negotiated_version,
                            hdr.correlation_id,
                            &Response::Fd(fd),
                            &[tracked.raw_fd()],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(err) => {
                        if send_reply(
                            &writer,
                            negotiated_version,
                            hdr.correlation_id,
                            &Response::from_error(&err),
                            &[],
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                }
            }
            Request::MapTransient {
                fd,
                offset,
                len,
                prot,
            } => {
                let resp = match require_active(role)
                    .and_then(|()| shared.map_transient(fd, offset, len, prot))
                {
                    Ok(info) => Response::TransientMapped(info),
                    Err(err) => Response::from_error(&err),
                };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::UnmapTransient { mapping_id } => {
                let resp =
                    match require_active(role).and_then(|()| shared.unmap_transient(mapping_id)) {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::ArmPoll { fd, events } => {
                let resp = match require_active(role).and_then(|()| shared.arm_poll(fd, events)) {
                    Ok(()) => Response::Ok,
                    Err(err) => Response::from_error(&err),
                };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
            Request::TakePollLatch { fd } => {
                let resp = match require_active(role).and_then(|()| shared.take_poll_latch(fd)) {
                    Ok(latch) => Response::PollLatched(latch),
                    Err(err) => Response::from_error(&err),
                };
                if send_reply(&writer, negotiated_version, hdr.correlation_id, &resp, &[]).is_err()
                {
                    break;
                }
            }
        }
    }

    shared.detach_connection(conn_id);
}
