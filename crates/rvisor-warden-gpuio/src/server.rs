//! Multi-threaded GPU device broker server (`BrokerServer`).
//!
//! Holds host device descriptors, a size-sealed fixed-address `memfd` shared parameter arena,
//! per-epoch decoupled-slot lock-free SHM ioctl rings serviced by a bounded worker thread pool,
//! generation-tokened edge-triggered `epoll` poll latches, and two-phase
//! `Standby`/`CommitActive`/`Detach` upgrade state with automatic last-detach teardown.
//! `CommitActive` fences the old epoch and waits for running ioctls before granting the
//! new ring. On timeout the standby can retry or detach while the broker has no active.
//!
//! Contains zero driver ABI knowledge.
//!
//! Lock hierarchy (strictly acyclic to prevent deadlocks):
//! `control_gate` -> `roles` -> `workers.state` -> leaf locks (`fds`, `mappings`, `poll`).

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{self, Permissions};
use std::io;
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::arena::SharedArena;
pub use crate::cli::BrokerConfig;
use crate::error::{BrokerError, Result};
use crate::poll::PollMonitor;
use crate::protocol::{
    AttachReply, AttachRole, BrokerFd, BrokerFdInfo, BrokerStateSnapshot, CommitReply, FdKind,
    IOCTL_FLAG_PATCHED, IoctlPatch, IoctlPatchKind, IoctlResult, MAX_IOCTL_PATCHES,
    MAX_TRANSIENT_SCATTER_RUNS, PROTOCOL_VERSION, Request, Response, TransientMapInfo,
    TransientMappingId, TransientScatterRun, WardenRole,
};
use crate::ring::{IoctlJobRequest, IoctlRing};
use crate::sys;
use crate::uds::UdsFrameReader;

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

/// Safe [`IoctlExecutor`] over a function of `(raw_fd, request, block)` for stand-in
/// drivers: the parameter block is copied into a private buffer and back, so the function
/// never sees the shared arena. `Err(errno)` fails the ioctl with that errno.
pub struct FnExecutor<F>(pub F);

impl<F> IoctlExecutor for FnExecutor<F>
where
    F: Fn(RawFd, u64, &mut [u8]) -> std::result::Result<i32, i32> + Send + Sync + 'static,
{
    unsafe fn execute(
        &self,
        raw_fd: RawFd,
        request: u64,
        arg: *mut libc::c_void,
        arena_len: u32,
    ) -> Result<i32> {
        let errno = |errno| BrokerError::from_errno(errno, "ioctl");
        if arena_len == 0 {
            return (self.0)(raw_fd, request, &mut []).map_err(errno);
        }
        let mut block = vec![0u8; arena_len as usize];
        // SAFETY: the trait contract gives `arena_len` valid bytes at `arg` when non-zero.
        unsafe { ptr::copy_nonoverlapping(arg.cast::<u8>(), block.as_mut_ptr(), block.len()) };
        let ret = (self.0)(raw_fd, request, &mut block).map_err(errno)?;
        // SAFETY: as above.
        unsafe { ptr::copy_nonoverlapping(block.as_ptr(), arg.cast::<u8>(), block.len()) };
        Ok(ret)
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

/// Per-worker private buffer for patched ioctls: `cap` read-write bytes followed by a
/// `PROT_NONE` guard page, so a driver reading past a relocated nested pointer faults with
/// `EFAULT` instead of touching broker heap.
struct PatchScratch {
    ptr: *mut u8,
    cap: usize,
}

impl PatchScratch {
    fn new(max_len: u32) -> Result<Self> {
        let page = sys::page_size();
        let cap = (max_len as usize).div_ceil(page) * page;
        Ok(Self {
            ptr: sys::mmap_anon_guarded(cap)?,
            cap,
        })
    }

    /// Start of a `len`-byte block placed (64-byte aligned) as close to the guard page as
    /// possible; the slack up to the guard page is zeroed so no earlier call's bytes remain.
    fn block(&self, len: usize) -> *mut u8 {
        let start = self.cap - len.next_multiple_of(64).min(self.cap);
        let slack_start = (start + len).min(self.cap);
        // SAFETY: `start <= slack_start <= self.cap`, all inside the read-write mapping.
        unsafe {
            self.ptr
                .add(slack_start)
                .write_bytes(0, self.cap - slack_start);
            self.ptr.add(start)
        }
    }
}

impl Drop for PatchScratch {
    fn drop(&mut self) {
        // SAFETY: `ptr` maps `cap` bytes plus one guard page, unmapped exactly once.
        let _ = unsafe { sys::munmap_region(self.ptr, self.cap + sys::page_size()) };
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
    commit_pending: bool,
    /// Every live client socket (including pre-`Attach`) so teardown unblocks all readers.
    streams: HashMap<ConnId, Arc<UnixStream>>,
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

/// One connection's socket for replies, `None` once a reply to it has failed.
struct ReplyWriter {
    stream: Mutex<Option<Arc<UnixStream>>>,
    within: Duration,
}

struct UdsIoctlJob {
    epoch: u64,
    req: IoctlJobRequest,
    correlation_id: u64,
    writer: Arc<ReplyWriter>,
}

struct WorkerState {
    epoch: u64,
    closed: bool,
    active_ring: Option<Arc<IoctlRing>>,
    uds_queue: VecDeque<UdsIoctlJob>,
}

struct WorkerHub {
    state: Mutex<WorkerState>,
    cv: Condvar,
    has_uds_jobs: AtomicBool,
    // Counts admitted ioctls, including those whose execution has not yet started.
    // FENCED blocks admission. Activation requires fenced zero and clears the bit.
    // Every ioctl writes the gate, and workers read the fields around it while they spin.
    gate: Gate,
    max_uds_queue: usize,
}

const FENCED: usize = 1 << (usize::BITS - 1);

#[repr(align(128))]
struct Gate(AtomicUsize);

struct RunningIoctl<'a>(&'a WorkerHub);

impl Drop for RunningIoctl<'_> {
    fn drop(&mut self) {
        if self.0.gate.0.fetch_sub(1, Ordering::SeqCst) == FENCED + 1 {
            // The waiter reads the gate under this mutex before it sleeps.
            drop(self.0.state.lock().unwrap_or_else(|e| e.into_inner()));
            self.0.cv.notify_all();
        }
    }
}

impl WorkerHub {
    fn new(workers: usize) -> Self {
        Self {
            state: Mutex::new(WorkerState {
                epoch: 0,
                closed: false,
                active_ring: None,
                uds_queue: VecDeque::new(),
            }),
            cv: Condvar::new(),
            has_uds_jobs: AtomicBool::new(false),
            gate: Gate(AtomicUsize::new(FENCED)),
            max_uds_queue: workers.saturating_mul(64).max(64),
        }
    }

    fn activate(&self, epoch: u64) -> Result<Arc<IoctlRing>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(BrokerError::Closed);
        }
        let ring = Arc::new(IoctlRing::create()?);
        if self
            .gate
            .0
            .compare_exchange(FENCED, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err(BrokerError::Busy);
        }
        state.epoch = epoch;
        state.active_ring = Some(Arc::clone(&ring));
        self.cv.notify_all();
        Ok(ring)
    }

    fn wait_for_idle(&self, timeout: Duration) -> Result<()> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let idle = || self.gate.0.load(Ordering::SeqCst) & !FENCED == 0;
        let _state = self
            .cv
            .wait_timeout_while(state, timeout, |_| !idle())
            .unwrap_or_else(|e| e.into_inner());
        if idle() {
            Ok(())
        } else {
            Err(BrokerError::CommitDrainTimeout)
        }
    }

    fn enqueue_uds_job(&self, job: UdsIoctlJob) -> Result<()> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if job.epoch != guard.epoch || guard.active_ring.is_none() {
            return Err(BrokerError::NotActive);
        }
        if guard.uds_queue.len() >= self.max_uds_queue {
            return Err(BrokerError::Busy);
        }
        guard.uds_queue.push_back(job);
        self.has_uds_jobs.store(true, Ordering::SeqCst);
        if let Some(ring) = &guard.active_ring {
            ring.wake_one_worker();
        }
        self.cv.notify_one();
        Ok(())
    }

    fn pop_uds_job(&self) -> Option<(UdsIoctlJob, RunningIoctl<'_>)> {
        if !self.has_uds_jobs.load(Ordering::SeqCst) {
            return None;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let job = guard.uds_queue.pop_front()?;
        if guard.uds_queue.is_empty() {
            self.has_uds_jobs.store(false, Ordering::SeqCst);
        }
        self.gate.0.fetch_add(1, Ordering::SeqCst);
        Some((job, RunningIoctl(self)))
    }

    /// Counts an ioctl claimed from `ring` as running, unless the hub is fenced or the ring is
    /// one an earlier fence revoked.
    fn start_ring_ioctl(&self, ring: &IoctlRing) -> Option<RunningIoctl<'_>> {
        self.gate
            .0
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |gate| {
                (gate & FENCED == 0).then_some(gate + 1)
            })
            .ok()?;
        let running = RunningIoctl(self);
        (!ring.is_revoked()).then_some(running)
    }

    fn fence(&self, closing: bool) -> Vec<UdsIoctlJob> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.closed |= closing;
        self.gate.0.fetch_or(FENCED, Ordering::SeqCst);
        if let Some(ring) = guard.active_ring.take() {
            ring.revoke();
        }
        let stale: Vec<UdsIoctlJob> = guard.uds_queue.drain(..).collect();
        self.has_uds_jobs.store(false, Ordering::SeqCst);
        self.cv.notify_all();
        stale
    }
}

#[cfg(test)]
thread_local! {
    /// A test's stand-in for a stale-reply thread that cannot start: this runs in its place.
    static STALE_SPAWN_FAILS_AFTER: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Hands the `NotActive` replies of fenced jobs to a thread of their own, so that a peer that
/// does not read holds up no caller. Nothing joins the thread; it ends when its writes do.
/// Returns false when it could not be started: the jobs are then dropped unanswered, and the
/// caller shuts their connection down, through a handle it took in the critical section that
/// fenced them.
#[must_use]
fn reject_stale_uds_jobs(stale: Vec<UdsIoctlJob>) -> bool {
    if stale.is_empty() {
        return true;
    }
    #[cfg(test)]
    if let Some(before_failing) = STALE_SPAWN_FAILS_AFTER.take() {
        before_failing();
        return false;
    }
    thread::Builder::new()
        .name("gpuio-stale-replies".into())
        .spawn(move || {
            let resp = Response::from_error(&BrokerError::NotActive);
            for job in &stale {
                if send_reply(&job.writer, job.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
        })
        .is_ok()
}

/// Rejects the fenced jobs of one connection, or ends that connection when it cannot.
fn drop_stale_uds_jobs(stale: Vec<UdsIoctlJob>, peer: Option<Arc<UnixStream>>) {
    if !reject_stale_uds_jobs(stale)
        && let Some(peer) = peer
    {
        let _ = peer.shutdown(Shutdown::Both);
    }
}

struct BrokerShared {
    config: BrokerConfig,
    arena: SharedArena,
    /// Linearizes fast control mutations (read lock) against `CommitActive` (write lock)
    /// so a demoted warden can never mutate state or steal a poll latch after commit returns.
    control_gate: RwLock<()>,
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
    fn new(config: BrokerConfig, executor: Arc<dyn IoctlExecutor>) -> Result<Self> {
        Ok(Self {
            arena: SharedArena::create(config.arena_base, config.arena_size)?,
            control_gate: RwLock::new(()),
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
                commit_pending: false,
                streams: HashMap::new(),
            }),
            poll: PollMonitor::start()?,
            workers: WorkerHub::new(config.workers),
            executor,
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_fd: Arc::new(sys::create_eventfd()?),
            config,
        })
    }

    fn trigger_shutdown(&self) {
        self.shutdown.store(true, Ordering::SeqCst);
        let (stale, streams) = {
            let roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            let streams: Vec<Arc<UnixStream>> = roles.streams.values().cloned().collect();
            (self.workers.fence(true), streams)
        };
        sys::signal_eventfd(self.shutdown_fd.as_raw_fd());
        let _ = reject_stale_uds_jobs(stale);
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
        let stat = sys::fstat_device(owned.as_raw_fd())?;
        let req_path = Path::new(path);
        let canon_path = Path::new(&canon);
        let needs_proc_devices = stat.is_char_device
            && matches!(
                crate::nv_query::parse_expected_nvidia_node(req_path)
                    .or_else(|| crate::nv_query::parse_expected_nvidia_node(canon_path)),
                Some(
                    crate::nv_query::ExpectedNvidiaNode::Uvm
                        | crate::nv_query::ExpectedNvidiaNode::UvmTools
                        | crate::nv_query::ExpectedNvidiaNode::MigCap(_)
                )
            );
        let proc_devices = needs_proc_devices
            .then(|| fs::read_to_string("/proc/devices").ok())
            .flatten();
        if let Err(detail) = crate::nv_query::validate_opened_nvidia_node(
            req_path,
            canon_path,
            stat,
            self.config.require_char_devices,
            proc_devices.as_deref(),
        ) {
            return Err(BrokerError::PathNotAllowed(detail));
        }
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

    fn map_transient_scatter(
        &self,
        runs: &[TransientScatterRun],
        prot: u32,
    ) -> Result<TransientMapInfo> {
        let allowed_prot = (libc::PROT_READ | libc::PROT_WRITE) as u32;
        if prot == 0 || (prot & !allowed_prot) != 0 {
            return Err(BrokerError::InvalidArgument(format!(
                "invalid transient map prot {prot:#x} (only PROT_READ|PROT_WRITE permitted)"
            )));
        }
        if runs.is_empty() || runs.len() > MAX_TRANSIENT_SCATTER_RUNS {
            return Err(BrokerError::InvalidArgument(format!(
                "transient scatter run count {} outside 1..={MAX_TRANSIENT_SCATTER_RUNS}",
                runs.len()
            )));
        }
        let page = sys::page_size() as u64;
        // Hold Arc<TrackedFd> across mmap so concurrent close_fd cannot close raw FDs mid-call.
        let mut tracked_fds = Vec::with_capacity(runs.len());
        let mut raw_runs = Vec::with_capacity(runs.len());
        for run in runs {
            if !run.offset.is_multiple_of(page) {
                return Err(BrokerError::InvalidArgument(format!(
                    "transient scatter offset {} is not page-aligned ({page})",
                    run.offset
                )));
            }
            if run.len == 0 || !run.len.is_multiple_of(page) {
                return Err(BrokerError::InvalidArgument(format!(
                    "transient scatter length {} must be non-zero and page-aligned ({page})",
                    run.len
                )));
            }
            let len_usize = usize::try_from(run.len).map_err(|_| {
                BrokerError::InvalidArgument("transient scatter run length overflows usize".into())
            })?;
            let tracked = self.get_fd(run.fd)?;
            let raw_fd = tracked.raw_fd();
            tracked_fds.push(tracked);
            raw_runs.push((raw_fd, run.offset, len_usize));
        }
        let (ptr, total_len) = sys::mmap_shared_scatter(&raw_runs, prot as i32)?;
        drop(tracked_fds);
        let mapping_id = TransientMappingId(self.next_mapping_id.fetch_add(1, Ordering::Relaxed));
        let broker_va = ptr as usize as u64;
        let mut mappings = self.mappings.lock().unwrap_or_else(|e| e.into_inner());
        mappings.insert(
            mapping_id,
            TransientMapping {
                ptr,
                len: total_len,
            },
        );
        Ok(TransientMapInfo {
            mapping_id,
            broker_va,
            len: total_len as u64,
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

    fn execute_ioctl(
        &self,
        req: IoctlJobRequest,
        scratch: &mut Option<PatchScratch>,
    ) -> Result<IoctlResult> {
        let patched = match req.flags {
            0 => false,
            IOCTL_FLAG_PATCHED => true,
            other => {
                return Err(BrokerError::InvalidArgument(format!(
                    "unknown ioctl flags {other:#x}"
                )));
            }
        };
        if !patched && req.patches != [IoctlPatch::NONE; MAX_IOCTL_PATCHES] {
            return Err(BrokerError::InvalidArgument(
                "ioctl patches without IOCTL_FLAG_PATCHED".into(),
            ));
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
            // SAFETY: `off + req.arena_len <= self.arena.size()` was just verified over
            // a size-sealed `memfd` mapping.
            unsafe { self.arena.as_ptr().add(off) }.cast::<libc::c_void>()
        } else {
            // Zero-length ioctls pass `arena_offset` directly as a scalar argument (e.g., 0 or int).
            req.arena_offset as usize as *mut libc::c_void
        };

        // Hold `Arc<TrackedFd>` across `ioctl` so the OS FD cannot be closed/reused in flight.
        let tracked = self.get_fd(req.fd)?;
        if patched {
            if scratch.is_none() {
                *scratch = Some(PatchScratch::new(self.config.max_ioctl_param_len)?);
            }
            let scratch = scratch.as_ref().expect("scratch initialized above");
            return self.execute_patched(&req, &tracked, arg_ptr.cast(), scratch);
        }
        // SAFETY: `tracked` keeps `raw_fd` open; `arg_ptr` is validated within the live arena
        // whenever `req.arena_len > 0`.
        let ret = unsafe {
            self.executor
                .execute(tracked.raw_fd(), req.request, arg_ptr, req.arena_len)?
        };
        Ok(IoctlResult { ret })
    }

    /// Copies the client block into broker-private `scratch`, applies the validated patches
    /// there, runs the ioctl on the copy, restores the patched bytes, and copies it back.
    ///
    /// Patched values never pass through client-writable memory between validation and the
    /// driver call. Patched fields are input-only: their original block bytes are restored.
    fn execute_patched(
        &self,
        req: &IoctlJobRequest,
        tracked: &TrackedFd,
        src: *mut u8,
        scratch: &PatchScratch,
    ) -> Result<IoctlResult> {
        let len = req.arena_len as usize;
        if len == 0 {
            return Err(BrokerError::InvalidArgument(
                "patched ioctl needs a non-empty arena block".into(),
            ));
        }
        let block_va = self.arena.base() + req.arena_offset;
        let dst = scratch.block(len);

        // Validate every patch before touching the copy.
        let mut held: [Option<Arc<TrackedFd>>; MAX_IOCTL_PATCHES] = [None, None];
        let mut ranges = [(0usize, 0usize); MAX_IOCTL_PATCHES];
        let mut kinds = [IoctlPatchKind::None; MAX_IOCTL_PATCHES];
        for (i, p) in req.patches.iter().enumerate() {
            kinds[i] = p.kind()?;
            let (offset, width) = match kinds[i] {
                IoctlPatchKind::None => continue,
                IoctlPatchKind::Fd { offset, fd } => {
                    held[i] = Some(self.get_fd(fd)?);
                    (offset, 4)
                }
                IoctlPatchKind::Ptr { offset } => (offset, 8),
            };
            if !offset.is_multiple_of(width) || offset + width > len {
                return Err(BrokerError::InvalidArgument(format!(
                    "ioctl patch [{offset}, +{width}) misaligned or outside {len}-byte block"
                )));
            }
            ranges[i] = (offset, width);
        }
        let [(o0, w0), (o1, w1)] = ranges;
        if w0 != 0 && w1 != 0 && o0 < o1 + w1 && o1 < o0 + w0 {
            return Err(BrokerError::InvalidArgument(
                "overlapping ioctl patches".into(),
            ));
        }

        // SAFETY: `src` covers `len` validated arena bytes; `dst` covers `len` bytes of the
        // private scratch; the regions are distinct mappings.
        unsafe { ptr::copy_nonoverlapping(src, dst, len) };
        let mut saved = [0u64; MAX_IOCTL_PATCHES];
        for i in 0..MAX_IOCTL_PATCHES {
            let (offset, _) = ranges[i];
            // SAFETY: `[offset, offset + width) ⊆ [0, len)` was checked above.
            let at = unsafe { dst.add(offset) };
            match kinds[i] {
                IoctlPatchKind::None => {}
                IoctlPatchKind::Fd { .. } => {
                    let raw = held[i]
                        .as_ref()
                        .expect("fd patch holds its descriptor")
                        .raw_fd();
                    // SAFETY: 4 in-bounds bytes of the private copy.
                    unsafe {
                        saved[i] = u64::from(at.cast::<u32>().read_unaligned());
                        at.cast::<i32>().write_unaligned(raw);
                    }
                }
                IoctlPatchKind::Ptr { .. } => {
                    // SAFETY: 8 in-bounds bytes of the private copy.
                    let target = unsafe { at.cast::<u64>().read_unaligned() };
                    let rel = target.wrapping_sub(block_va);
                    if target < block_va || rel >= len as u64 {
                        return Err(BrokerError::InvalidArgument(format!(
                            "relocated pointer {target:#x} outside its ioctl block"
                        )));
                    }
                    saved[i] = target;
                    // SAFETY: 8 in-bounds bytes; `dst + rel` stays inside the copy.
                    unsafe { at.cast::<u64>().write_unaligned(dst as u64 + rel) };
                }
            }
        }

        // SAFETY: `tracked` and `held` keep every descriptor open across the call; `dst`
        // covers `len` bytes followed by at most 63 slack bytes and the guard page.
        let res = unsafe {
            self.executor
                .execute(tracked.raw_fd(), req.request, dst.cast(), req.arena_len)
        };

        for i in 0..MAX_IOCTL_PATCHES {
            // SAFETY: same in-bounds ranges as above.
            let at = unsafe { dst.add(ranges[i].0) };
            match kinds[i] {
                IoctlPatchKind::None => {}
                // SAFETY: same in-bounds ranges as above.
                IoctlPatchKind::Fd { .. } => unsafe {
                    at.cast::<u32>().write_unaligned(saved[i] as u32);
                },
                // SAFETY: same in-bounds ranges as above.
                IoctlPatchKind::Ptr { .. } => unsafe { at.cast::<u64>().write_unaligned(saved[i]) },
            }
        }
        // SAFETY: same ranges as the copy-in above, in the opposite direction.
        unsafe { ptr::copy_nonoverlapping(dst, src, len) };
        drop(held);
        Ok(IoctlResult { ret: res? })
    }

    fn snapshot_state(&self, conn_id: ConnId) -> BrokerStateSnapshot {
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
            protocol_version: PROTOCOL_VERSION,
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

    /// Checks role + epoch for `conn_id` under `roles.lock()` (caller holds `control_gate.read()`).
    fn check_active_role(&self, conn_id: ConnId) -> Result<u64> {
        let roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
        match roles.role_of(conn_id) {
            Some(WardenRole::Active) => Ok(roles.epoch),
            Some(WardenRole::Standby) => Err(BrokerError::StandbyRestricted),
            Some(WardenRole::Demoted) | None => Err(BrokerError::NotActive),
        }
    }

    fn activate(&self, roles: &mut RoleState, conn_id: ConnId) -> Result<Arc<IoctlRing>> {
        let epoch = roles.epoch + 1;
        let ring = self.workers.activate(epoch)?;
        roles.epoch = epoch;
        roles.active = Some(conn_id);
        roles.has_ever_attached = true;
        Ok(ring)
    }

    fn commit_active(
        &self,
        conn_id: ConnId,
        notifier: Option<Arc<OwnedFd>>,
    ) -> Result<(CommitReply, Arc<IoctlRing>)> {
        let (stale, old_peer) = {
            let _gate = self.control_gate.write().unwrap_or_else(|e| e.into_inner());
            let mut roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            if roles.standby != Some(conn_id) {
                return Err(BrokerError::NotStandby);
            }
            roles.commit_pending = true;
            let old_active = roles.active.take();
            if let Some(old_active) = old_active {
                roles.demoted.insert(old_active);
            }
            self.poll.set_notifier(None);
            let old_peer = old_active.and_then(|id| roles.streams.get(&id).cloned());
            (self.workers.fence(false), old_peer)
        };
        drop_stale_uds_jobs(stale, old_peer);
        self.workers
            .wait_for_idle(self.config.commit_drain_timeout)?;

        // This connection's handler owns the standby until it returns. A direct
        // active attach cannot take its place while commit_pending is set.
        let mut roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
        let ring = self.activate(&mut roles, conn_id)?;
        roles.commit_pending = false;
        roles.standby = None;
        self.poll.set_notifier(notifier);
        Ok((
            CommitReply {
                epoch: roles.epoch,
                has_ring: true,
            },
            ring,
        ))
    }

    fn detach_connection(&self, conn_id: ConnId) {
        let (should_teardown, stale_jobs, peer) = {
            let mut roles = self.roles.lock().unwrap_or_else(|e| e.into_inner());
            let peer = roles.streams.remove(&conn_id);
            let mut stale = Vec::new();
            if roles.active == Some(conn_id) {
                roles.active = None;
                stale = self.workers.fence(false);
            }
            if roles.standby == Some(conn_id) {
                roles.standby = None;
                roles.commit_pending = false;
            }
            roles.demoted.remove(&conn_id);
            let teardown =
                roles.has_ever_attached && roles.active.is_none() && roles.standby.is_none();
            (teardown, stale, peer)
        };

        drop_stale_uds_jobs(stale_jobs, peer);
        if should_teardown {
            self.trigger_shutdown();
        }
    }
}

/// RAII cleanup guard ensuring every accepted connection (even pre-`Attach`) is removed
/// from `roles.streams` and accounted for on every return path.
struct ConnGuard {
    shared: Arc<BrokerShared>,
    conn_id: ConnId,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.shared.detach_connection(self.conn_id);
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
        if config.reply_send_timeout.is_zero() {
            return Err(BrokerError::InvalidArgument(
                "reply_send_timeout must be non-zero".into(),
            ));
        }

        let shared = Arc::new(BrokerShared::new(config, executor)?);
        let socket_path = &shared.config.socket_path;
        let listener = UnixListener::bind(socket_path).map_err(|e| {
            let errno = e.raw_os_error().unwrap_or(libc::EIO);
            BrokerError::from_errno(errno, "UnixListener::bind")
        })?;
        // Restrict listening socket permissions to owner-only (`0o600`).
        if let Err(e) = fs::set_permissions(socket_path, Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(socket_path);
            let errno = e.raw_os_error().unwrap_or(libc::EIO);
            return Err(BrokerError::from_errno(errno, "chmod(socket)"));
        }
        if let Err(e) = listener.set_nonblocking(true) {
            let _ = fs::remove_file(socket_path);
            return Err(e.into());
        }

        let mut worker_handles = Vec::with_capacity(shared.config.workers);
        for idx in 0..shared.config.workers {
            let s = Arc::clone(&shared);
            match thread::Builder::new()
                .name(format!("gpuio-worker-{idx}"))
                .spawn(move || ioctl_worker_loop(&s))
            {
                Ok(h) => worker_handles.push(h),
                Err(e) => {
                    // Clean up already-spawned workers and unlink socket on partial-init failure.
                    shared.trigger_shutdown();
                    for h in worker_handles {
                        let _ = h.join();
                    }
                    let _ = fs::remove_file(&shared.config.socket_path);
                    return Err(BrokerError::Internal(format!(
                        "failed to spawn worker {idx}: {e}"
                    )));
                }
            }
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
    /// Joins all worker and connection threads, unmaps transient mappings, closes the host
    /// file descriptors of the table, and removes the listening socket file before returning.
    /// A stale-reply thread may outlive the server until its last send completes or times out.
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

        // Teardown sequence: close active ring & all streams (including pre-Attach), join
        // workers and connection handlers, release transient mappings & host FDs, unlink socket.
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
    let mut scratch = None;
    while !shared.shutdown.load(Ordering::Acquire) {
        // 1. Drain any UDS-fallback ioctl job first.
        if let Some((uds_job, running)) = shared.workers.pop_uds_job() {
            let res = shared.execute_ioctl(uds_job.req, &mut scratch);
            drop(running);
            let resp = match res {
                Ok(res) => Response::Ioctl(res),
                Err(err) => Response::from_error(&err),
            };
            let _ = send_reply(&uds_job.writer, uds_job.correlation_id, &resp, &[]);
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

        // 3. Service lock-free SHM ring slots directly until locally revoked or UDS job arrives.
        while !shared.shutdown.load(Ordering::Acquire) && !ring.is_revoked() {
            if shared.workers.has_uds_jobs.load(Ordering::SeqCst) {
                break;
            }
            if let Some(job) = ring.try_claim() {
                let res = if let Some(_running) = shared.workers.start_ring_ioctl(&ring) {
                    shared.execute_ioctl(job.request(), &mut scratch)
                } else {
                    Err(BrokerError::NotActive)
                };
                job.complete(res);
                continue;
            }
            ring.wait_for_work(|| {
                shared.shutdown.load(Ordering::SeqCst)
                    || shared.workers.has_uds_jobs.load(Ordering::SeqCst)
            });
        }
    }
}

fn send_reply(
    writer: &ReplyWriter,
    correlation_id: u64,
    resp: &Response,
    fds: &[RawFd],
) -> Result<()> {
    let mut guard = writer.stream.lock().unwrap_or_else(|e| e.into_inner());
    let stream = guard.as_ref().ok_or(BrokerError::Closed)?;
    let result = resp
        .encode(correlation_id, fds.len())
        .and_then(|(hdr, payload)| {
            sys::send_with_fds(
                stream.as_raw_fd(),
                &hdr.encode(),
                &payload,
                fds,
                Some(writer.within),
            )
        });
    if result.is_err() {
        let _ = stream.shutdown(Shutdown::Both);
        *guard = None;
    }
    result
}

fn handle_connection(shared: Arc<BrokerShared>, conn_id: ConnId, stream: UnixStream) {
    let stream = Arc::new(stream);

    // Register stream immediately under `roles.lock()` so a concurrent shutdown always
    // unblocks pre-`Attach` connections instead of hanging `conn_handles.join()`.
    {
        let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
        if shared.shutdown.load(Ordering::SeqCst) {
            return;
        }
        roles.streams.insert(conn_id, Arc::clone(&stream));
    }
    let _conn_guard = ConnGuard {
        shared: Arc::clone(&shared),
        conn_id,
    };

    let writer = Arc::new(ReplyWriter {
        stream: Mutex::new(Some(Arc::clone(&stream))),
        within: shared.config.reply_send_timeout,
    });
    let mut reader = UdsFrameReader::new(stream.as_raw_fd());

    // Step 1: First message MUST be `Attach` (Active or Standby) at PROTOCOL_VERSION.
    let (hdr, payload, _fds) = match reader.recv_frame() {
        Ok(frame) => frame,
        Err(_) => return,
    };
    let req = match Request::decode(&hdr, &payload) {
        Ok(r) => r,
        Err(err) => {
            let _ = send_reply(
                &writer,
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    };

    match req {
        Request::Attach { role } => {
            let attach_res: Result<(AttachReply, Option<Arc<IoctlRing>>)> = (|| {
                let mut roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                match role {
                    AttachRole::Active => {
                        if roles.active.is_some() {
                            return Err(BrokerError::AlreadyActive);
                        }
                        if roles.commit_pending {
                            return Err(BrokerError::Busy);
                        }
                        let ring = shared.activate(&mut roles, conn_id)?;
                        let reply = AttachReply {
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
                        let reply = AttachReply {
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
                    let arena_raw = shared.arena.fd().as_raw_fd();
                    let send_res = if let Some(ring) = &maybe_ring {
                        send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw, ring.fd().as_raw_fd()],
                        )
                    } else {
                        send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::Attach(reply),
                            &[arena_raw],
                        )
                    };
                    if send_res.is_err() {
                        return;
                    }
                }
                Err(err) => {
                    let _ = send_reply(
                        &writer,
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
                hdr.correlation_id,
                &Response::from_error(&err),
                &[],
            );
            return;
        }
    }

    // Write end of this connection's readiness pipe (`PollNotifier`), closed when it ends.
    let mut notifier: Option<Arc<OwnedFd>> = None;

    // Step 2: Main control loop for this attached warden connection.
    loop {
        let (hdr, payload, mut fds) = match reader.recv_frame() {
            Ok(frame) => frame,
            Err(_) => break,
        };

        let req = match Request::decode(&hdr, &payload) {
            Ok(r) => r,
            Err(err) => {
                let _ = send_reply(
                    &writer,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                );
                break;
            }
        };

        match req {
            Request::Attach { .. } => {
                let err = BrokerError::Protocol("connection already attached".into());
                if send_reply(
                    &writer,
                    hdr.correlation_id,
                    &Response::from_error(&err),
                    &[],
                )
                .is_err()
                {
                    break;
                }
            }
            Request::Ping { nonce } => {
                let epoch = shared.roles.lock().unwrap_or_else(|e| e.into_inner()).epoch;
                if send_reply(
                    &writer,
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
                let snap = shared.snapshot_state(conn_id);
                if send_reply(&writer, hdr.correlation_id, &Response::State(snap), &[]).is_err() {
                    break;
                }
            }
            Request::Detach => {
                let _ = send_reply(&writer, hdr.correlation_id, &Response::Ok, &[]);
                break;
            }
            Request::CommitActive => match shared.commit_active(conn_id, notifier.clone()) {
                Ok((reply, new_ring)) => {
                    if send_reply(
                        &writer,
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
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            },
            Request::OpenDevice { path, flags } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.open_device(&path, flags))
                    {
                        Ok(fd) => Response::Fd(fd),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::CloseFd { fd } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.close_fd(fd))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::Ioctl {
                fd,
                request,
                arena_offset,
                arena_len,
                flags,
                patches,
            } => {
                let enqueue_res = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    shared.check_active_role(conn_id).and_then(|epoch| {
                        let job = UdsIoctlJob {
                            epoch,
                            req: IoctlJobRequest {
                                fd,
                                request,
                                arena_offset,
                                arena_len,
                                flags,
                                patches,
                            },
                            correlation_id: hdr.correlation_id,
                            writer: Arc::clone(&writer),
                        };
                        shared.workers.enqueue_uds_job(job)
                    })
                };
                if let Err(err) = enqueue_res
                    && send_reply(
                        &writer,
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
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared.check_active_role(conn_id).and_then(|_| {
                        let fd = fds.pop().ok_or_else(|| {
                            BrokerError::InvalidArgument(
                                "ImportFd missing attached SCM_RIGHTS fd".into(),
                            )
                        })?;
                        shared.import_fd(fd, flags)
                    }) {
                        Ok(bfd) => Response::Fd(bfd),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::ExportFd { fd } => {
                // Allowed for Active and Standby (read-only inspection); rejected for Demoted.
                let lookup_res = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    let role = {
                        let roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                        roles.role_of(conn_id)
                    };
                    match role {
                        Some(WardenRole::Active | WardenRole::Standby) => shared.get_fd(fd),
                        Some(WardenRole::Demoted) | None => Err(BrokerError::NotActive),
                    }
                };
                match lookup_res {
                    Ok(tracked) => {
                        if send_reply(
                            &writer,
                            hdr.correlation_id,
                            &Response::FdExported(fd),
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
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.map_transient(fd, offset, len, prot))
                    {
                        Ok(info) => Response::TransientMapped(info),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::MapTransientScatter { prot, runs } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.map_transient_scatter(&runs, prot))
                    {
                        Ok(info) => Response::TransientMapped(info),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::UnmapTransient { mapping_id } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.unmap_transient(mapping_id))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::ArmPoll { fd, events } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.arm_poll(fd, events))
                    {
                        Ok(()) => Response::Ok,
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::TakePollLatch { fd } => {
                let resp = {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    match shared
                        .check_active_role(conn_id)
                        .and_then(|_| shared.take_poll_latch(fd))
                    {
                        Ok(latch) => Response::PollLatched(latch),
                        Err(err) => Response::from_error(&err),
                    }
                };
                if send_reply(&writer, hdr.correlation_id, &resp, &[]).is_err() {
                    break;
                }
            }
            Request::PollNotifier => {
                let res = if notifier.is_some() {
                    Err(BrokerError::InvalidArgument(
                        "PollNotifier already taken on this connection".into(),
                    ))
                } else {
                    let _read_gate = shared
                        .control_gate
                        .read()
                        .unwrap_or_else(|e| e.into_inner());
                    sys::create_notify_pipe().and_then(|(read, write)| {
                        let write = Arc::new(write);
                        let roles = shared.roles.lock().unwrap_or_else(|e| e.into_inner());
                        match roles.role_of(conn_id) {
                            Some(WardenRole::Active) => {
                                shared.poll.set_notifier(Some(Arc::clone(&write)));
                            }
                            Some(WardenRole::Standby) => {}
                            Some(WardenRole::Demoted) | None => return Err(BrokerError::NotActive),
                        }
                        notifier = Some(write);
                        Ok(read)
                    })
                };
                let sent = match res {
                    Ok(read) => send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::PollNotifier,
                        &[read.as_raw_fd()],
                    ),
                    Err(err) => send_reply(
                        &writer,
                        hdr.correlation_id,
                        &Response::from_error(&err),
                        &[],
                    ),
                };
                if sent.is_err() {
                    break;
                }
            }
        }
    }
    if let Some(pipe) = &notifier {
        shared.poll.clear_notifier(pipe);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn a_claim_from_a_revoked_ring_is_refused_after_activation() {
        let workers = WorkerHub::new(1);
        let old = workers.activate(1).unwrap();
        let client = Arc::clone(&old);
        let deadline = Instant::now() + Duration::from_secs(10);
        let submitter = thread::spawn(move || {
            client.submit_and_wait_while(IoctlJobRequest::plain(BrokerFd(1), 1, 0, 0), || {
                Instant::now() < deadline
            })
        });
        let claim = loop {
            if let Some(claim) = old.try_claim() {
                break claim;
            }
            assert!(Instant::now() < deadline);
            thread::yield_now();
        };
        assert!(workers.fence(false).is_empty());
        let new = workers.activate(2).unwrap();
        assert!(workers.start_ring_ioctl(&new).is_some());
        let result = workers
            .start_ring_ioctl(&old)
            .map(|_| IoctlResult { ret: 0 })
            .ok_or(BrokerError::NotActive);
        claim.complete(result);
        assert_eq!(submitter.join().unwrap(), Err(BrokerError::NotActive));
    }

    #[test]
    fn a_fenced_job_whose_reply_thread_cannot_start_ends_its_connection() {
        let mut config = BrokerConfig::new("unused");
        config.arena_base = 0x0000_3300_0000_0000;
        let shared = Arc::new(BrokerShared::new(config, Arc::new(RealIoctlExecutor)).unwrap());
        let (mut blue_peer, blue) = UnixStream::pair().unwrap();
        let blue = Arc::new(blue);
        let held_by_a_worker = Arc::new(ReplyWriter {
            stream: Mutex::new(Some(Arc::clone(&blue))),
            within: shared.config.reply_send_timeout,
        });
        {
            let mut roles = shared.roles.lock().unwrap();
            roles.streams.insert(ConnId(1), blue);
            shared.activate(&mut roles, ConnId(1)).unwrap();
            roles.standby = Some(ConnId(2));
        }
        shared
            .workers
            .enqueue_uds_job(UdsIoctlJob {
                epoch: 1,
                req: IoctlJobRequest::plain(BrokerFd(1), 1, 0, 0),
                correlation_id: 7,
                writer: Arc::clone(&held_by_a_worker),
            })
            .unwrap();

        let blue_handler_ends = Arc::clone(&shared);
        STALE_SPAWN_FAILS_AFTER.set(Some(Box::new(move || {
            blue_handler_ends.detach_connection(ConnId(1))
        })));
        let (reply, _ring) = shared.commit_active(ConnId(2), None).unwrap();
        assert_eq!(reply.epoch, 2);

        blue_peer
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        assert_eq!(io::Read::read(&mut blue_peer, &mut [0u8; 1]).unwrap(), 0);
        drop(held_by_a_worker);
    }
}
