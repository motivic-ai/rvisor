//! Reusable attribute-file framework (`show` / `store` / `TransactionAttr` / `notify`)
//! for virtual/synthetic filesystems:
//! - `procfs` & `sysfs` (`W2`)
//! - `cgroupfs` (`W5`)
//! - `/proc/net` & `/proc/sys/net` (`rvisor-kernel-net`, Issue #13)
//! - `/run/rvisor` guest interface (`S8`: `events`, `meta`, and per-open transaction
//!   knobs `snapshot` / `fork` so an unwound write never re-triggers after restore!)

use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Dentry, FileDescription, Inode};
use rvisor_kernel_table::{Handle, QuiescenceDomain, RegisteredThread, held_lock_count};

use crate::abi::{OpenFlags, PollEvents, S_IFREG, SeekFrom, Stat};
use crate::fs::{CreateInodeSpec, Filesystem, FilesystemConfig, FsBacking};
use crate::name::host_to_errno;
use crate::ops::{FileKind, FileOpContext, FileOps, ReadinessListener};

/// Context supplied to [`AttrOps`] callbacks (`on_open`, `on_close`, `show`, `store`,
/// `transact`, `read_transaction`, `poll_readiness`).
#[derive(Copy, Clone, Debug)]
pub struct AttrContext {
    pub file: Handle<FileDescription>,
    pub inode: Handle<Inode>,
    pub ino: u64,
    /// Monotonic identifier unique to this open file description (`FileDescMeta::backend_id`).
    pub open_id: u64,
    /// Current byte offset for read operations (`0` for non-read hooks).
    pub offset: u64,
    pub flags: OpenFlags,
    pub uid: u32,
    pub gid: u32,
}

/// Read / transaction lifecycle semantics for an attribute file.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum AttrReadMode {
    /// Generate content once on first `read` or `pread`, caching that immutable snapshot
    /// for the lifetime of the open file description (even across `lseek(0)` and repeated
    /// `read`/`pread` calls at offset 0).
    SnapshotOnOpen,
    /// Regenerate fresh content on every read at `offset == 0`, serving continuation
    /// chunks (`offset > 0`) from the buffer captured at `offset == 0` until EOF.
    #[default]
    FreshOnOffsetZero,
    /// Delegate directly to [`AttrOps::show_chunk`] at arbitrary offsets without buffering.
    Streaming,
    /// Per-open single-shot transaction file (M3 `/run/rvisor/{snapshot,fork}` knobs):
    /// `write()` executes `transact()` at most once per open `FileDescription` using an
    /// `Idle -> InProgress -> Done(Vec<u8>)` state machine (dropping the per-open lock
    /// while `transact()` runs, returning `EBUSY` to concurrent or subsequent writes, and
    /// reverting `InProgress -> Idle` if `transact()` returns an error). Subsequent
    /// `read()` / `pread()` calls stream the committed response without re-executing.
    Transaction,
}

// ---------------------------------------------------------------------------
// Lock-order-safe readiness / event notification hook (`AttrNotifier`)
// ---------------------------------------------------------------------------

/// Deferred listener notifications captured by [`AttrNotifier::notify_deferred`] while
/// holding kernel locks. Call [`Self::dispatch`] strictly after dropping all kernel
/// locks (`held_lock_count() == 0`).
#[must_use = "call DeferredAttrNotify::dispatch() after dropping all kernel locks"]
pub struct DeferredAttrNotify {
    events: PollEvents,
    listeners: Vec<Arc<dyn ReadinessListener>>,
}

impl DeferredAttrNotify {
    /// Deliver all snapshotted [`ReadinessListener::on_ready`] callbacks.
    ///
    /// # Panics
    /// Panics if the calling thread currently holds any kernel lock guard
    /// (`held_lock_count() != 0`), enforcing Hazard O:D6.2 lock-order safety.
    pub fn dispatch(self) {
        assert_eq!(
            held_lock_count(),
            0,
            "DeferredAttrNotify::dispatch must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );
        for listener in self.listeners {
            listener.on_ready(self.events);
        }
    }

    /// Number of snapshotted listeners awaiting dispatch.
    #[inline]
    pub fn listener_count(&self) -> usize {
        self.listeners.len()
    }
}

/// Wait-queue / readiness notifier for pollable attribute files and event counters
/// (such as `/run/rvisor/events`).
///
/// # Lock-order contract (Hazard O:D6.2)
/// [`ReadinessListener::on_ready`] callbacks may acquire wait-queue / epoll locks,
/// so synchronous [`Self::notify`] asserts `held_lock_count() == 0`. Callers holding
/// any kernel lock MUST instead use [`Self::notify_deferred`] (and call
/// [`DeferredAttrNotify::dispatch`] after releasing all kernel locks) or call
/// [`Self::record_event`] under lock and [`Self::dispatch_listeners`] from a
/// `DeferredList::drain` pass once `held_lock_count() == 0`.
pub struct AttrNotifier {
    sequence: AtomicU64,
    ready: AtomicU32,
    next_listener_id: AtomicU64,
    listeners: Mutex<Vec<(u64, Arc<dyn ReadinessListener>)>>,
    wait_mu: Mutex<u64>,
    wait_cv: Condvar,
}

impl AttrNotifier {
    pub fn new(initial: PollEvents) -> Self {
        Self {
            sequence: AtomicU64::new(0),
            ready: AtomicU32::new(initial.bits()),
            next_listener_id: AtomicU64::new(1),
            listeners: Mutex::new(Vec::new()),
            wait_mu: Mutex::new(0),
            wait_cv: Condvar::new(),
        }
    }

    /// Record readiness `events`, bump the monotonic event sequence, wake blocked
    /// `wait_since` waiters, and synchronously deliver [`ReadinessListener::on_ready`]
    /// to all subscribed listeners outside all internal locks.
    ///
    /// # Panics
    /// Panics if the calling thread holds any kernel lock (`held_lock_count() != 0`).
    /// Use [`Self::notify_deferred`] when notifying from inside a kernel lock.
    pub fn notify(&self, events: PollEvents) -> u64 {
        assert_eq!(
            held_lock_count(),
            0,
            "AttrNotifier::notify must be called with zero kernel locks held (holding {}); use notify_deferred() when holding locks",
            held_lock_count()
        );
        let (new_seq, deferred) = self.notify_deferred(events);
        deferred.dispatch();
        new_seq
    }

    /// Record readiness `events`, bump the monotonic event sequence, wake blocked
    /// `wait_since` waiters, and return a [`DeferredAttrNotify`] handle so callers
    /// holding kernel locks can invoke [`DeferredAttrNotify::dispatch`] strictly
    /// after dropping all kernel locks (`held_lock_count() == 0`).
    pub fn notify_deferred(&self, events: PollEvents) -> (u64, DeferredAttrNotify) {
        let new_seq = self.record_event(events);
        let listeners: Vec<Arc<dyn ReadinessListener>> = {
            let guard = self.listeners.lock().unwrap();
            guard.iter().map(|(_, l)| Arc::clone(l)).collect()
        };
        (new_seq, DeferredAttrNotify { events, listeners })
    }

    /// Record readiness `events`, bump the monotonic sequence, and wake `wait_since`
    /// waiters without invoking [`ReadinessListener::on_ready`] synchronously.
    ///
    /// Pair with a `DeferredList` push under lock and [`Self::dispatch_listeners`]
    /// during `DeferredList::drain` once `held_lock_count() == 0`.
    pub fn record_event(&self, events: PollEvents) -> u64 {
        self.ready.fetch_or(events.bits(), Ordering::AcqRel);
        let new_seq = self.sequence.fetch_add(1, Ordering::AcqRel) + 1;

        {
            let mut seq_guard = self.wait_mu.lock().unwrap();
            // Monotonic max: out-of-order concurrent notify() calls must NEVER
            // regress `*seq_guard` or drop wakeups for `wait_since` waiters.
            *seq_guard = (*seq_guard).max(new_seq);
            self.wait_cv.notify_all();
        }
        new_seq
    }

    /// Snapshot and invoke [`ReadinessListener::on_ready`] for all currently subscribed
    /// listeners.
    ///
    /// # Panics
    /// Panics if the calling thread holds any kernel lock (`held_lock_count() != 0`).
    pub fn dispatch_listeners(&self, events: PollEvents) {
        assert_eq!(
            held_lock_count(),
            0,
            "AttrNotifier::dispatch_listeners must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );
        let snapshot: Vec<Arc<dyn ReadinessListener>> = {
            let guard = self.listeners.lock().unwrap();
            guard.iter().map(|(_, l)| Arc::clone(l)).collect()
        };
        for listener in snapshot {
            listener.on_ready(events);
        }
    }

    /// Clear level-triggered readiness bits (for example after consuming an event).
    pub fn clear(&self, events: PollEvents) {
        self.ready.fetch_and(!events.bits(), Ordering::AcqRel);
    }

    /// Current readiness mask.
    #[inline]
    pub fn readiness(&self) -> PollEvents {
        PollEvents(self.ready.load(Ordering::Acquire))
    }

    /// Current monotonic notification sequence number.
    #[inline]
    pub fn sequence(&self) -> u64 {
        self.sequence.load(Ordering::Acquire)
    }

    /// Subscribe a [`ReadinessListener`], returning its registration token.
    pub fn subscribe(&self, listener: Arc<dyn ReadinessListener>) -> u64 {
        let id = self.next_listener_id.fetch_add(1, Ordering::Relaxed);
        self.listeners.lock().unwrap().push((id, listener));
        id
    }

    /// Unsubscribe a previously registered listener token.
    pub fn unsubscribe(&self, token: u64) {
        let mut guard = self.listeners.lock().unwrap();
        guard.retain(|(id, _)| *id != token);
    }

    /// Block until `sequence() > seen_seq` (returning `Some(new_seq)`) or until `timeout`
    /// elapses (`None`). Uses `Host::monotonic_nanos()` (Rule H1).
    pub fn wait_since(&self, seen_seq: u64, timeout: Option<Duration>) -> Option<u64> {
        let mut guard = self.wait_mu.lock().unwrap();
        let cur_seq = (*guard).max(self.sequence.load(Ordering::Acquire));
        if cur_seq > seen_seq {
            return Some(cur_seq);
        }
        match timeout {
            None => loop {
                let seq = (*guard).max(self.sequence.load(Ordering::Acquire));
                if seq > seen_seq {
                    return Some(seq);
                }
                guard = self.wait_cv.wait(guard).unwrap();
            },
            Some(dur) => {
                let dur_ns = u64::try_from(dur.as_nanos()).unwrap_or(u64::MAX);
                let deadline_ns = host().monotonic_nanos().saturating_add(dur_ns);
                loop {
                    let seq = (*guard).max(self.sequence.load(Ordering::Acquire));
                    if seq > seen_seq {
                        return Some(seq);
                    }
                    let now_ns = host().monotonic_nanos();
                    if now_ns >= deadline_ns {
                        return None;
                    }
                    let rem = Duration::from_nanos(deadline_ns - now_ns);
                    let (new_guard, _) = self.wait_cv.wait_timeout(guard, rem).unwrap();
                    guard = new_guard;
                }
            }
        }
    }
}

impl Default for AttrNotifier {
    fn default() -> Self {
        Self::new(PollEvents::EMPTY)
    }
}

// ---------------------------------------------------------------------------
// Core `AttrOps` trait + ergonomic implementations
// ---------------------------------------------------------------------------

/// Operations defining a virtual attribute file.
pub trait AttrOps: Send + Sync {
    /// Permission bits (`0o444`, `0o644`, `0o600`, ...; `S_IFREG` is added automatically).
    fn mode(&self) -> u32 {
        0o444
    }

    /// Read/transaction buffering semantics.
    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    /// Format the full file contents into `out` (used by `SnapshotOnOpen` and `FreshOnOffsetZero`).
    fn show(&self, _ctx: &AttrContext, _out: &mut Vec<u8>) -> Result<(), Errno> {
        Ok(())
    }

    /// Thread-aware variant of [`Self::show`] (default: delegates to [`Self::show`]).
    ///
    /// Used by virtual filesystems that inspect lock-free columnar tables (`TaskTables`,
    /// `MountTable`) during attribute reads (`/proc/mounts`, `/proc/<pid>/*`, `cgroup.procs`).
    fn show_with_thread(
        &self,
        _thread: &RegisteredThread,
        ctx: &AttrContext,
        out: &mut Vec<u8>,
    ) -> Result<(), Errno> {
        self.show(ctx, out)
    }

    /// Streaming read override (used when `read_mode() == AttrReadMode::Streaming`).
    fn show_chunk(&self, ctx: &AttrContext, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        let mut full = Vec::new();
        self.show(ctx, &mut full)?;
        let off = offset as usize;
        if off >= full.len() {
            return Ok(0);
        }
        let n = (full.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&full[off..off + n]);
        Ok(n)
    }

    /// Validate and apply a write payload (default: read-only `EACCES`).
    fn store(&self, _ctx: &AttrContext, _data: &[u8]) -> Result<usize, Errno> {
        Err(Errno::EACCES)
    }

    /// Thread-aware variant of [`Self::store`] (default: delegates to [`Self::store`]).
    ///
    /// Used by virtual filesystems that inspect lock-free columnar tables (`TaskTables`)
    /// during attribute writes (for example `/proc/<pid>/task/<tid>/comm`).
    fn store_with_thread(
        &self,
        _thread: &RegisteredThread,
        ctx: &AttrContext,
        data: &[u8],
    ) -> Result<usize, Errno> {
        self.store(ctx, data)
    }

    /// Optional hook invoked when a new open file description is created for this
    /// attribute node (strictly outside `AttrFileStore` and `FdTable` locks).
    ///
    /// Returning `Err(errno)` aborts `open(2)` without invoking [`Self::on_close`].
    fn on_open(&self, _ctx: &AttrContext) -> Result<(), Errno> {
        Ok(())
    }

    /// Optional hook invoked when the last reference to an open file description is
    /// released (`FileOps::release`, strictly outside `AttrFileStore` and `FdTable` locks).
    fn on_close(&self, _ctx: &AttrContext) {}

    /// Execute a single-shot per-open transaction and return the response bytes to be
    /// served by subsequent `read()` calls on the same open file description.
    fn transact(&self, ctx: &AttrContext, data: &[u8]) -> Result<Vec<u8>, Errno> {
        let _ = self.store(ctx, data)?;
        Ok(Vec::new())
    }

    /// Optional read hook for `AttrReadMode::Transaction` nodes that manage per-open
    /// transaction responses externally (for example deferred / clone-resolved transactions).
    ///
    /// Returning `Ok(Some(bytes))` serves `bytes` at `ctx.offset`; returning `Ok(None)`
    /// falls back to [`AttrFileStore`]'s built-in per-open transaction buffer.
    fn read_transaction(&self, _ctx: &AttrContext) -> Result<Option<Vec<u8>>, Errno> {
        Ok(None)
    }

    /// Optional non-blocking response length hint for `SeekFrom::End` on
    /// `AttrReadMode::Transaction` nodes implementing [`Self::read_transaction`].
    fn transaction_len(&self, _ctx: &AttrContext) -> Option<u64> {
        None
    }

    /// Non-blocking readiness mask for `poll` / `epoll`.
    fn poll_readiness(&self, _ctx: &AttrContext) -> PollEvents {
        if let Some(n) = self.notifier() {
            return n.readiness();
        }
        let m = self.mode();
        let mut ev = PollEvents::EMPTY;
        if (m & 0o444) != 0 {
            ev |= PollEvents::IN;
        }
        if (m & 0o222) != 0 {
            ev |= PollEvents::OUT;
        }
        ev
    }

    /// Optional [`AttrNotifier`] for event-driven / pollable attribute files.
    fn notifier(&self) -> Option<&AttrNotifier> {
        None
    }
}

/// Closure-backed read-only attribute file (`show`).
pub struct ReadOnlyAttr<F> {
    mode: u32,
    read_mode: AttrReadMode,
    show_fn: F,
}

impl<F> ReadOnlyAttr<F>
where
    F: Fn(&AttrContext, &mut Vec<u8>) -> Result<(), Errno> + Send + Sync + 'static,
{
    pub fn new(show_fn: F) -> Arc<Self> {
        Arc::new(Self {
            mode: 0o444,
            read_mode: AttrReadMode::FreshOnOffsetZero,
            show_fn,
        })
    }

    pub fn with_mode(mode: u32, read_mode: AttrReadMode, show_fn: F) -> Arc<Self> {
        Arc::new(Self {
            mode: mode & 0o777,
            read_mode,
            show_fn,
        })
    }
}

impl<F> AttrOps for ReadOnlyAttr<F>
where
    F: Fn(&AttrContext, &mut Vec<u8>) -> Result<(), Errno> + Send + Sync + 'static,
{
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        self.read_mode
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        (self.show_fn)(ctx, out)
    }
}

/// Closure-backed read-write attribute file (`show` + `store`).
pub struct ReadWriteAttr<S, W> {
    mode: u32,
    read_mode: AttrReadMode,
    show_fn: S,
    store_fn: W,
    notifier: Option<AttrNotifier>,
}

impl<S, W> ReadWriteAttr<S, W>
where
    S: Fn(&AttrContext, &mut Vec<u8>) -> Result<(), Errno> + Send + Sync + 'static,
    W: Fn(&AttrContext, &[u8]) -> Result<usize, Errno> + Send + Sync + 'static,
{
    pub fn new(mode: u32, show_fn: S, store_fn: W) -> Arc<Self> {
        Arc::new(Self {
            mode: mode & 0o777,
            read_mode: AttrReadMode::FreshOnOffsetZero,
            show_fn,
            store_fn,
            notifier: None,
        })
    }

    pub fn with_notifier(
        mode: u32,
        read_mode: AttrReadMode,
        show_fn: S,
        store_fn: W,
        initial: PollEvents,
    ) -> Arc<Self> {
        Arc::new(Self {
            mode: mode & 0o777,
            read_mode,
            show_fn,
            store_fn,
            notifier: Some(AttrNotifier::new(initial)),
        })
    }
}

impl<S, W> AttrOps for ReadWriteAttr<S, W>
where
    S: Fn(&AttrContext, &mut Vec<u8>) -> Result<(), Errno> + Send + Sync + 'static,
    W: Fn(&AttrContext, &[u8]) -> Result<usize, Errno> + Send + Sync + 'static,
{
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        self.read_mode
    }

    fn show(&self, ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        (self.show_fn)(ctx, out)
    }

    fn store(&self, ctx: &AttrContext, data: &[u8]) -> Result<usize, Errno> {
        (self.store_fn)(ctx, data)
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        self.notifier.as_ref()
    }
}

/// Per-open single-shot transaction attribute file (for M3 `/run/rvisor/{snapshot,fork}` knobs).
///
/// Guarantees that each open file description executes `transact_fn` **at most once**:
/// a second `write()` on the same open FD returns `EBUSY`, and `read()` returns the stored
/// transaction response (supporting multi-chunk reads and `lseek(0)` re-reads without ever
/// re-triggering the transaction).
pub struct TransactionAttr<F> {
    mode: u32,
    transact_fn: F,
}

impl<F> TransactionAttr<F>
where
    F: Fn(&AttrContext, &[u8]) -> Result<Vec<u8>, Errno> + Send + Sync + 'static,
{
    pub fn new(mode: u32, transact_fn: F) -> Arc<Self> {
        Arc::new(Self {
            mode: mode & 0o777,
            transact_fn,
        })
    }
}

impl<F> AttrOps for TransactionAttr<F>
where
    F: Fn(&AttrContext, &[u8]) -> Result<Vec<u8>, Errno> + Send + Sync + 'static,
{
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::Transaction
    }

    fn transact(&self, ctx: &AttrContext, data: &[u8]) -> Result<Vec<u8>, Errno> {
        (self.transact_fn)(ctx, data)
    }
}

/// Event-counter attribute file backed by an atomic counter and [`AttrNotifier`]
/// (models `/run/rvisor/events` counters such as `cloned` / `resumed` and pollable knobs).
pub struct EventCounterAttr {
    label: String,
    counter: AtomicU64,
    notifier: AttrNotifier,
    mode: u32,
}

impl EventCounterAttr {
    pub fn new(label: impl Into<String>) -> Arc<Self> {
        Arc::new(Self {
            label: label.into(),
            counter: AtomicU64::new(0),
            notifier: AttrNotifier::new(PollEvents::EMPTY),
            mode: 0o444,
        })
    }

    /// Increment the event counter and notify all poll / epoll / blocking waiters.
    pub fn bump(&self) -> u64 {
        let v = self.counter.fetch_add(1, Ordering::AcqRel) + 1;
        self.notifier.notify(PollEvents::IN | PollEvents::PRI);
        v
    }

    /// Current counter value.
    pub fn count(&self) -> u64 {
        self.counter.load(Ordering::Acquire)
    }

    /// Clear level-triggered readiness bits (after a consumer acknowledges).
    pub fn clear_readiness(&self) {
        self.notifier.clear(PollEvents::IN | PollEvents::PRI);
    }

    /// Direct access to the underlying [`AttrNotifier`].
    pub fn event_notifier(&self) -> &AttrNotifier {
        &self.notifier
    }
}

impl AttrOps for EventCounterAttr {
    fn mode(&self) -> u32 {
        self.mode
    }

    fn read_mode(&self) -> AttrReadMode {
        AttrReadMode::FreshOnOffsetZero
    }

    fn show(&self, _ctx: &AttrContext, out: &mut Vec<u8>) -> Result<(), Errno> {
        use std::io::Write;
        let _ = writeln!(
            out,
            "{} {}",
            self.label,
            self.counter.load(Ordering::Acquire)
        );
        Ok(())
    }

    fn notifier(&self) -> Option<&AttrNotifier> {
        Some(&self.notifier)
    }
}

// ---------------------------------------------------------------------------
// Per-open state store & `FileOps` implementation for `FileKind::ATTR`
// ---------------------------------------------------------------------------

/// Three-state per-open transaction machine so `open_arc` is NEVER held across `node.transact`.
enum TxState {
    /// No transaction has committed or is currently running on this open file description.
    Idle,
    /// A `write()` is currently executing `AttrOps::transact(...)` outside `open_arc.lock()`.
    /// Any concurrent `write()` immediately observes `EBUSY` without blocking.
    InProgress,
    /// Transaction succeeded and committed its response bytes permanently for this open FD.
    Done(Vec<u8>),
}

/// RAII rollback guard ensuring `TxState::InProgress` reverts to `TxState::Idle` if
/// `AttrOps::transact` returns an `Err(...)` (e.g. `EINVAL` validation error) or unwinds.
struct TxRollbackGuard<'a> {
    open_arc: &'a Mutex<AttrOpenState>,
    committed: bool,
}

impl Drop for TxRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.committed
            && let Ok(mut st) = self.open_arc.lock()
            && matches!(st.tx_state, TxState::InProgress)
        {
            st.tx_state = TxState::Idle;
        }
    }
}

struct AttrOpenState {
    /// Cached formatted payload for `SnapshotOnOpen` / `FreshOnOffsetZero`.
    buffer: Option<Vec<u8>>,
    /// Per-open single-shot transaction state (`Idle | InProgress | Done(Vec<u8>)`).
    tx_state: TxState,
}

impl AttrOpenState {
    fn new() -> Self {
        Self {
            buffer: None,
            tx_state: TxState::Idle,
        }
    }
}

/// Shared attribute-file registry and per-open state manager owned by [`crate::Vfs`].
///
/// Plugs into [`crate::FileOpsRegistry`] under [`FileKind::ATTR`].
pub struct AttrFileStore {
    next_node_id: AtomicU64,
    next_open_id: AtomicU64,
    nodes: RwLock<HashMap<u64, Arc<dyn AttrOps>>>,
    opens: RwLock<HashMap<u64, Arc<Mutex<AttrOpenState>>>>,
}

impl AttrFileStore {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            next_node_id: AtomicU64::new(1),
            next_open_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
            opens: RwLock::new(HashMap::new()),
        })
    }

    /// Register an [`AttrOps`] handler and return its unique `node_id` (stored in `InodeMeta::backend_id`).
    pub fn register_node(&self, attr: Arc<dyn AttrOps>) -> u64 {
        let id = self.next_node_id.fetch_add(1, Ordering::Relaxed);
        self.nodes.write().unwrap().insert(id, attr);
        id
    }

    /// Remove an [`AttrOps`] handler when its inode is freed.
    pub fn unregister_node(&self, node_id: u64) {
        self.nodes.write().unwrap().remove(&node_id);
    }

    /// Look up the [`AttrOps`] handler for `node_id`.
    pub fn get_node(&self, node_id: u64) -> Option<Arc<dyn AttrOps>> {
        self.nodes.read().unwrap().get(&node_id).cloned()
    }

    /// Allocate per-open state for a newly opened attribute `FileDescription`.
    /// Returns the `open_id` stored in `FileDescMeta::backend_id`.
    pub fn alloc_open(&self) -> u64 {
        let id = self.next_open_id.fetch_add(1, Ordering::Relaxed);
        self.opens
            .write()
            .unwrap()
            .insert(id, Arc::new(Mutex::new(AttrOpenState::new())));
        id
    }

    fn get_open(&self, open_id: u64) -> Option<Arc<Mutex<AttrOpenState>>> {
        self.opens.read().unwrap().get(&open_id).cloned()
    }

    /// Release per-open attribute state for `open_id` (used by `FileOps::release` and OOM rollback).
    pub fn release_open(&self, open_id: u64) {
        self.opens.write().unwrap().remove(&open_id);
    }

    /// Mark an open attribute file description's transaction state as already completed
    /// (`TxState::Done`), preventing subsequent `write()` calls from re-submitting a
    /// single-shot transaction after snapshot/restore (`Errno::EBUSY`).
    pub fn mark_transaction_done(&self, open_id: u64) {
        if let Some(open_arc) = self.get_open(open_id) {
            open_arc.lock().unwrap().tx_state = TxState::Done(Vec::new());
        }
    }

    pub(crate) fn take_open(&self, open_id: u64) -> bool {
        self.opens.write().unwrap().remove(&open_id).is_some()
    }

    /// Invoke [`AttrOps::on_open`] for a newly opened attribute `FileDescription` strictly
    /// outside all `AttrFileStore` locks. On error, removes `open_id` so subsequent
    /// teardown does not fire [`AttrOps::on_close`].
    pub(crate) fn notify_open(
        &self,
        file: Handle<FileDescription>,
        inode: Handle<Inode>,
        ino: u64,
        flags: OpenFlags,
        open_id: u64,
        node_id: u64,
    ) -> Result<(), Errno> {
        let Some(node) = self.get_node(node_id) else {
            self.release_open(open_id);
            return Err(Errno::ENOENT);
        };
        let attr_ctx = AttrContext {
            file,
            inode,
            ino,
            open_id,
            offset: 0,
            flags,
            uid: 0,
            gid: 0,
        };
        if let Err(e) = node.on_open(&attr_ctx) {
            self.release_open(open_id);
            return Err(e);
        }
        Ok(())
    }

    /// Number of currently live per-open attribute state entries (for diagnostics / leak tests).
    pub fn active_open_count(&self) -> usize {
        self.opens.read().unwrap().len()
    }

    /// Number of currently registered attribute node handlers (for diagnostics / leak tests).
    pub fn active_node_count(&self) -> usize {
        self.nodes.read().unwrap().len()
    }

    fn read_snapshot_on_open(
        &self,
        thread: &RegisteredThread,
        open_arc: &Mutex<AttrOpenState>,
        node: &dyn AttrOps,
        attr_ctx: &AttrContext,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, Errno> {
        // Fast path: already snapshotted for this open file description.
        {
            let st = open_arc.lock().unwrap();
            if let Some(data) = st.buffer.as_deref() {
                return Ok(copy_slice_at(data, offset, buf));
            }
        }
        // Slow path: invoke `node.show_with_thread(...)` strictly OUTSIDE `open_arc.lock()`.
        let mut generated = Vec::new();
        node.show_with_thread(thread, attr_ctx, &mut generated)?;
        // Populate ONLY if still `None` (immutable once populated, even at offset 0).
        let mut st = open_arc.lock().unwrap();
        let data = st.buffer.get_or_insert(generated);
        Ok(copy_slice_at(data, offset, buf))
    }

    fn build_attr_ctx(&self, ctx: &FileOpContext<'_>) -> AttrContext {
        self.build_attr_ctx_at(ctx, 0)
    }

    fn build_attr_ctx_at(&self, ctx: &FileOpContext<'_>, offset: u64) -> AttrContext {
        let ino = ctx
            .fs
            .and_then(|fs| fs.read_inode_meta(ctx.inode).ok())
            .map_or(0, |m| m.ino);
        AttrContext {
            file: ctx.file,
            inode: ctx.inode,
            ino,
            open_id: ctx.backend_id,
            offset,
            flags: ctx.flags,
            uid: 0,
            gid: 0,
        }
    }
}

impl Default for AttrFileStore {
    fn default() -> Self {
        Self {
            next_node_id: AtomicU64::new(1),
            next_open_id: AtomicU64::new(1),
            nodes: RwLock::new(HashMap::new()),
            opens: RwLock::new(HashMap::new()),
        }
    }
}

impl FileOps for AttrFileStore {
    fn read(&self, ctx: &FileOpContext<'_>, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let node = self.get_node(ctx.backend_aux).ok_or(Errno::ENOENT)?;
        let offset = ctx.offset.load(Ordering::Acquire);
        let attr_ctx = self.build_attr_ctx_at(ctx, offset);

        let n = match node.read_mode() {
            AttrReadMode::Streaming => node.show_chunk(&attr_ctx, offset, buf)?,
            AttrReadMode::SnapshotOnOpen => {
                let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                self.read_snapshot_on_open(
                    ctx.thread,
                    &open_arc,
                    node.as_ref(),
                    &attr_ctx,
                    offset,
                    buf,
                )?
            }
            AttrReadMode::FreshOnOffsetZero => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                let cached = if offset > 0 {
                    let st = open_arc.lock().unwrap();
                    st.buffer.as_deref().map(|d| copy_slice_at(d, offset, buf))
                } else {
                    None
                };
                if let Some(n) = cached {
                    n
                } else {
                    // Generate strictly OUTSIDE `open_arc.lock()`.
                    let mut generated = Vec::new();
                    node.show_with_thread(ctx.thread, &attr_ctx, &mut generated)?;
                    let mut st = open_arc.lock().unwrap();
                    let data = if offset == 0 {
                        st.buffer = Some(generated);
                        st.buffer.as_deref().unwrap_or(&[])
                    } else {
                        st.buffer.get_or_insert(generated).as_slice()
                    };
                    copy_slice_at(data, offset, buf)
                }
            }
            AttrReadMode::Transaction => {
                if let Some(resp) = node.read_transaction(&attr_ctx)? {
                    copy_slice_at(&resp, offset, buf)
                } else {
                    let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                    let st = open_arc.lock().unwrap();
                    match &st.tx_state {
                        TxState::Done(resp) => copy_slice_at(resp, offset, buf),
                        TxState::Idle | TxState::InProgress => 0,
                    }
                }
            }
        };

        ctx.offset
            .store(offset.saturating_add(n as u64), Ordering::Release);
        Ok(n)
    }

    fn pread(&self, ctx: &FileOpContext<'_>, offset: u64, buf: &mut [u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_readable() {
            return Err(Errno::EBADF);
        }
        let node = self.get_node(ctx.backend_aux).ok_or(Errno::ENOENT)?;
        let attr_ctx = self.build_attr_ctx_at(ctx, offset);
        match node.read_mode() {
            AttrReadMode::Streaming => node.show_chunk(&attr_ctx, offset, buf),
            AttrReadMode::Transaction => {
                if let Some(resp) = node.read_transaction(&attr_ctx)? {
                    Ok(copy_slice_at(&resp, offset, buf))
                } else {
                    let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                    let st = open_arc.lock().unwrap();
                    match &st.tx_state {
                        TxState::Done(resp) => Ok(copy_slice_at(resp, offset, buf)),
                        TxState::Idle | TxState::InProgress => Ok(0),
                    }
                }
            }
            AttrReadMode::SnapshotOnOpen => {
                let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                self.read_snapshot_on_open(
                    ctx.thread,
                    &open_arc,
                    node.as_ref(),
                    &attr_ctx,
                    offset,
                    buf,
                )
            }
            AttrReadMode::FreshOnOffsetZero => {
                if buf.is_empty() {
                    return Ok(0);
                }
                let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
                if offset > 0 {
                    let st = open_arc.lock().unwrap();
                    if let Some(data) = st.buffer.as_deref() {
                        return Ok(copy_slice_at(data, offset, buf));
                    }
                }
                let mut generated = Vec::new();
                node.show_with_thread(ctx.thread, &attr_ctx, &mut generated)?;
                let mut st = open_arc.lock().unwrap();
                let data = if offset == 0 {
                    st.buffer = Some(generated);
                    st.buffer.as_deref().unwrap_or(&[])
                } else {
                    st.buffer.get_or_insert(generated).as_slice()
                };
                Ok(copy_slice_at(data, offset, buf))
            }
        }
    }

    fn write(&self, ctx: &FileOpContext<'_>, data: &[u8]) -> Result<usize, Errno> {
        if !ctx.flags.is_writable() {
            return Err(Errno::EBADF);
        }
        let node = self.get_node(ctx.backend_aux).ok_or(Errno::ENOENT)?;
        let attr_ctx = self.build_attr_ctx(ctx);

        if node.read_mode() == AttrReadMode::Transaction {
            let open_arc = self.get_open(ctx.backend_id).ok_or(Errno::EBADF)?;
            {
                let mut st = open_arc.lock().unwrap();
                match st.tx_state {
                    TxState::Idle => st.tx_state = TxState::InProgress,
                    TxState::InProgress | TxState::Done(_) => return Err(Errno::EBUSY),
                }
            }
            // `open_arc` lock is DROPPED before invoking `node.transact(...)`.
            // If `transact` returns `Err` (e.g. validation error) or unwinds, `rollback`
            // reverts `InProgress -> Idle` so a subsequent valid write can proceed.
            let mut rollback = TxRollbackGuard {
                open_arc: &open_arc,
                committed: false,
            };
            let response = node.transact(&attr_ctx, data)?;
            {
                let mut st = open_arc.lock().unwrap();
                st.tx_state = TxState::Done(response);
                rollback.committed = true;
            }
            ctx.offset.store(0, Ordering::Release);
            return Ok(data.len());
        }

        node.store_with_thread(ctx.thread, &attr_ctx, data)
    }

    fn lseek(&self, ctx: &FileOpContext<'_>, whence: SeekFrom) -> Result<u64, Errno> {
        if ctx.flags.contains(OpenFlags::PATH) {
            return Err(Errno::EBADF);
        }
        let cur = ctx.offset.load(Ordering::Acquire);
        let next = match whence {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => cur.checked_add_signed(delta).ok_or(Errno::EINVAL)?,
            SeekFrom::End(delta) => {
                let attr_ctx = self.build_attr_ctx(ctx);
                let external_len = self
                    .get_node(ctx.backend_aux)
                    .and_then(|node| node.transaction_len(&attr_ctx));
                let end_len = if let Some(len) = external_len {
                    len
                } else if let Some(open_arc) = self.get_open(ctx.backend_id) {
                    let st = open_arc.lock().unwrap();
                    match &st.tx_state {
                        TxState::Done(resp) => resp.len() as u64,
                        TxState::Idle | TxState::InProgress => {
                            st.buffer.as_ref().map_or(0, |b| b.len() as u64)
                        }
                    }
                } else {
                    0
                };
                end_len.checked_add_signed(delta).ok_or(Errno::EINVAL)?
            }
        };
        ctx.offset.store(next, Ordering::Release);
        Ok(next)
    }

    fn poll_readiness(&self, ctx: &FileOpContext<'_>) -> PollEvents {
        let Some(node) = self.get_node(ctx.backend_aux) else {
            return PollEvents::NVAL;
        };
        let attr_ctx = self.build_attr_ctx(ctx);
        node.poll_readiness(&attr_ctx)
    }

    fn release(&self, ctx: &FileOpContext<'_>) {
        if self.take_open(ctx.backend_id)
            && let Some(node) = self.get_node(ctx.backend_aux)
        {
            let attr_ctx = self.build_attr_ctx(ctx);
            node.on_close(&attr_ctx);
        }
    }

    fn stat(&self, ctx: &FileOpContext<'_>) -> Result<Stat, Errno> {
        let fs = ctx.fs.ok_or(Errno::EBADF)?;
        fs.stat_inode(ctx.inode)
    }

    fn register_waiter(
        &self,
        ctx: &FileOpContext<'_>,
        listener: Arc<dyn ReadinessListener>,
    ) -> Result<u64, Errno> {
        let node = self.get_node(ctx.backend_aux).ok_or(Errno::ENOENT)?;
        let notifier = node.notifier().ok_or(Errno::EOPNOTSUPP)?;
        Ok(notifier.subscribe(listener))
    }

    fn unregister_waiter(&self, ctx: &FileOpContext<'_>, token: u64) {
        if let Some(node) = self.get_node(ctx.backend_aux)
            && let Some(notifier) = node.notifier()
        {
            notifier.unsubscribe(token);
        }
    }

    fn supports_epoll(&self, ctx: &FileOpContext<'_>) -> bool {
        self.get_node(ctx.backend_aux)
            .is_some_and(|node| node.notifier().is_some())
    }
}

#[inline]
fn copy_slice_at(data: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let off = offset as usize;
    if off >= data.len() || dst.is_empty() {
        return 0;
    }
    let n = (data.len() - off).min(dst.len());
    dst[..n].copy_from_slice(&data[off..off + n]);
    n
}

// ---------------------------------------------------------------------------
// Mountable `AttrTree` / `AttrFs` synthetic filesystem builder
// ---------------------------------------------------------------------------

struct AttrFsBacking {
    store: Arc<AttrFileStore>,
}

impl FsBacking for AttrFsBacking {
    fn supports_lookup_miss(&self) -> bool {
        false
    }

    fn allows_namespace_mutations(&self) -> bool {
        false
    }

    fn on_inode_free_with_thread(
        &self,
        _thread: &RegisteredThread,
        _ino: u64,
        _inode: Handle<Inode>,
        file_kind: FileKind,
        backend_id: u64,
        _nlink: u32,
    ) {
        if file_kind == FileKind::ATTR && backend_id != 0 {
            self.store.unregister_node(backend_id);
        }
    }
}

/// Mountable synthetic attribute filesystem (e.g., `procfs`, `sysfs`, `cgroupfs`,
/// `/proc/net`, `/run/rvisor`) backed by its own per-FS columnar [`Filesystem`].
pub struct AttrTree {
    fs: Arc<Filesystem>,
    store: Arc<AttrFileStore>,
}

impl AttrTree {
    /// Construct a new [`AttrTree`] registered against `store` (typically `vfs.attr_store()`).
    pub fn new(
        quiescence: Arc<QuiescenceDomain>,
        thread: &RegisteredThread,
        fs_type: &'static str,
        store: Arc<AttrFileStore>,
    ) -> Result<Self, Errno> {
        let config = FilesystemConfig::compact(fs_type);
        let backing = Arc::new(AttrFsBacking {
            store: Arc::clone(&store),
        });
        let fs =
            Filesystem::new(quiescence, thread, config, Some(backing)).map_err(host_to_errno)?;
        Ok(Self { fs, store })
    }

    /// Underlying per-FS [`Filesystem`] to mount into [`crate::Vfs`].
    #[inline]
    pub fn filesystem(&self) -> Arc<Filesystem> {
        Arc::clone(&self.fs)
    }

    /// Ensure all directory components in `path` exist (like `mkdir -p`), returning
    /// the leaf directory handle.
    pub fn mkdir_p(&self, thread: &RegisteredThread, path: &[u8]) -> Result<Handle<Dentry>, Errno> {
        let mut cur = self.fs.root_dentry();
        for comp in path.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            match self.fs.lookup_child_pinned(thread, cur, comp) {
                Ok(existing) => {
                    self.fs.unpin_dentry(thread, existing);
                    cur = existing;
                }
                Err(Errno::ENOENT) => {
                    let spec = CreateInodeSpec::directory(0o555);
                    let (d, _) = self.fs.create_entry(thread, cur, comp, &spec, false)?;
                    cur = d;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(cur)
    }

    /// Add an attribute file at `path` (creating intermediate directories automatically).
    pub fn add_file(
        &self,
        thread: &RegisteredThread,
        path: &[u8],
        attr: Arc<dyn AttrOps>,
    ) -> Result<(Handle<Dentry>, Handle<Inode>), Errno> {
        let trimmed = path.strip_prefix(b"/").unwrap_or(path);
        let (dir_slice, name) = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
            None => (&b""[..], trimmed),
        };
        if name.is_empty() {
            return Err(Errno::EINVAL);
        }
        let parent = self.mkdir_p(thread, dir_slice)?;
        let node_id = self.store.register_node(Arc::clone(&attr));
        let spec = CreateInodeSpec {
            mode: S_IFREG | (attr.mode() & 0o777),
            uid: 0,
            gid: 0,
            rdev: 0,
            file_kind: FileKind::ATTR,
            backend_id: node_id,
            size: 0,
            symlink_target: None,
            evictable: Some(false),
            explicit_ino: None,
            content: Handle::INVALID,
        };
        match self.fs.create_entry(thread, parent, name, &spec, false) {
            Ok(pair) => Ok(pair),
            Err(e) => {
                self.store.unregister_node(node_id);
                Err(e)
            }
        }
    }

    /// Remove an attribute file at `path`.
    pub fn remove_file(&self, thread: &RegisteredThread, path: &[u8]) -> Result<(), Errno> {
        let trimmed = path.strip_prefix(b"/").unwrap_or(path);
        let (dir_slice, name) = match trimmed.iter().rposition(|&b| b == b'/') {
            Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
            None => (&b""[..], trimmed),
        };
        let mut cur = self.fs.root_dentry();
        for comp in dir_slice.split(|&b| b == b'/').filter(|c| !c.is_empty()) {
            let next = self.fs.lookup_child_pinned(thread, cur, comp)?;
            self.fs.unpin_dentry(thread, next);
            cur = next;
        }
        self.fs.unlink(thread, cur, name)
    }
}
