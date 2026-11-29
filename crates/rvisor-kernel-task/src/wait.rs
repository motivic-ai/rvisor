//! Narrow two-kind wait interface (`WaitKind::Interruptible` vs `WaitKind::Short`)
//! backed by one host thread per guest thread for G1.
//!
//! # Invariants
//! - Every blocking wait calls [`RegisteredThread::go_offline`], which:
//!   1. Asserts `held_lock_count() == 0` (enforcing no kernel lock guard across
//!      any blocking point).
//!   2. Marks the host thread offline for epoch reclamation while **retaining**
//!      [`PrivateOwner<Task>`](rvisor_kernel_table::PrivateOwner) (`OwnershipState::Running`).
//! - [`WaitKind::Interruptible`] wakes immediately on a pending stop-the-world
//!   request or an unblocked pending signal so the syscall can unwind cleanly
//!   (keeping its [`RestartRecord`](crate::RestartRecord) intact) and restart.
//! - [`WaitKind::Short`] ignores stop-the-world requests and pending signals and
//!   waits until the underlying event completes (or an optional timeout elapses),
//!   preventing stops from aborting mid-commit syscalls.

use core::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering, fence};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::time::Duration;

use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

use crate::clock::{ClockRebase, Deadline};

/// Maximum single `Condvar::wait_timeout` slice (1 hour) so huge user deadlines
/// near `u64::MAX` never overflow `std::time::Instant` inside the host stdlib.
const MAX_WAIT_SLICE_NANOS: u64 = 3_600 * 1_000_000_000;

/// Number of lock-free waiter slots per direct chunk.
const WAITER_CHUNK_SHIFT: u32 = 8; // 256 tasks per chunk
const WAITER_CHUNK_LEN: usize = 1 << WAITER_CHUNK_SHIFT;
const WAITER_CHUNK_MASK: usize = WAITER_CHUNK_LEN - 1;
/// Number of direct chunks (`64 * 256 = 16,384` tasks with lock-free lookup).
const DIRECT_WAITER_CHUNKS: usize = 64;
const DIRECT_WAITER_LIMIT: usize = DIRECT_WAITER_CHUNKS * WAITER_CHUNK_LEN;

/// Narrow wait classification enforced at every kernel blocking point.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WaitKind {
    /// Interruptible wait (readiness, sleep, futex, lease).
    ///
    /// Returns early with [`WaitResult::InterruptedByStop`] on a stop-the-world
    /// request or [`WaitResult::InterruptedBySignal`] on an unblocked pending
    /// signal. Must be placed strictly before any uncommitted syscall side effect.
    Interruptible,
    /// Non-interruptible short wait (paging in guest memory or fetching a blob
    /// from the pager).
    ///
    /// Ignores stop-the-world requests and pending signals; a stop waits for
    /// this thread up to a timeout and retries rather than aborting mid-commit.
    Short,
}

/// Outcome of a blocking wait call.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum WaitResult {
    /// Explicitly woken by a wait-queue or event notification.
    Woken,
    /// The armed absolute [`Deadline`] expired.
    TimedOut,
    /// Interrupted early by a stop-the-world or task-stop request (only for
    /// [`WaitKind::Interruptible`]).
    InterruptedByStop,
    /// Interrupted early by an unblocked deliverable signal (only for
    /// [`WaitKind::Interruptible`]).
    InterruptedBySignal,
}

/// Outcome of an absolute-deadline interruptible sleep.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum SleepResult {
    /// Sleep reached its armed absolute deadline.
    Completed,
    /// Interrupted early by a stop-the-world request; `RestartRecord` retains
    /// the armed absolute deadline.
    InterruptedByStop { remaining_nanos: u64 },
    /// Interrupted early by an unblocked deliverable signal; `remaining_nanos`
    /// is computed directly from `deadline.expiry_nanos.saturating_sub(now)`.
    InterruptedBySignal { remaining_nanos: u64 },
}

/// Snapshot of a task's event wakeup sequence taken **before** checking a wait
/// predicate or attaching to a wait queue, eliminating lost-wakeup races.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct WaitTicket {
    pub(crate) event_seq: u64,
}

#[derive(Debug)]
struct WaiterInner {
    event_seq: u64,
    signal_seq: u64,
    stop_seq: u64,
}

/// Per-task runtime parking state (never serialized in snapshots).
#[repr(C, align(64))]
#[derive(Debug)]
pub(crate) struct TaskWaiter {
    /// Currently live task generation bound to this waiter slot (`0` = unbound).
    generation: AtomicU32,
    /// `true` while the owning thread is blocked in [`WaitKind::Interruptible`].
    in_interruptible_wait: AtomicBool,
    /// `true` while the owning thread is blocked in [`WaitKind::Short`].
    in_short_wait: AtomicBool,
    /// `true` while the owning task has parked at a stop-the-world safe point
    /// (having surrendered `PrivateOwner<Task>` via `park_owner`).
    parked_for_stop: AtomicBool,
    /// Leaf mutex guarding wait sequence counters (never takes any `LockLevel` lock).
    inner: Mutex<WaiterInner>,
    cvar: Condvar,
}

impl TaskWaiter {
    fn new() -> Self {
        Self {
            generation: AtomicU32::new(0),
            in_interruptible_wait: AtomicBool::new(false),
            in_short_wait: AtomicBool::new(false),
            parked_for_stop: AtomicBool::new(false),
            inner: Mutex::new(WaiterInner {
                event_seq: 0,
                signal_seq: 0,
                stop_seq: 0,
            }),
            cvar: Condvar::new(),
        }
    }

    fn bind(&self, generation: u32) {
        self.in_interruptible_wait.store(false, Ordering::Relaxed);
        self.in_short_wait.store(false, Ordering::Relaxed);
        self.parked_for_stop.store(false, Ordering::Relaxed);
        let mut inner = self.inner.lock().unwrap();
        inner.event_seq = inner.event_seq.wrapping_add(1);
        inner.signal_seq = inner.signal_seq.wrapping_add(1);
        inner.stop_seq = inner.stop_seq.wrapping_add(1);
        self.generation.store(generation, Ordering::Release);
    }

    fn unbind(&self, generation: u32) {
        if self
            .generation
            .compare_exchange(generation, 0, Ordering::AcqRel, Ordering::Relaxed)
            .is_ok()
        {
            self.parked_for_stop.store(false, Ordering::Release);
            let mut inner = self.inner.lock().unwrap();
            inner.event_seq = inner.event_seq.wrapping_add(1);
            self.cvar.notify_all();
        }
    }

    #[inline]
    fn prepare_wait(&self) -> WaitTicket {
        let inner = self.inner.lock().unwrap();
        WaitTicket {
            event_seq: inner.event_seq,
        }
    }

    #[inline]
    fn wake_event(&self, expected_gen: u32) -> bool {
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        inner.event_seq = inner.event_seq.wrapping_add(1);
        self.cvar.notify_all();
        true
    }

    #[inline]
    fn wake_signal(&self, expected_gen: u32) -> bool {
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        // Dekker fence pairing with `block_on_waiter`'s `flag.store(true, Release); fence(SeqCst)`:
        // caller has already published `pending_summary` / `group_exiting` with `Release`.
        // If the task is not blocked in an interruptible wait, skip the mutex completely.
        fence(Ordering::SeqCst);
        if !self.in_interruptible_wait.load(Ordering::Acquire) {
            return false;
        }
        let mut inner = self.inner.lock().unwrap();
        if self.generation.load(Ordering::Acquire) != expected_gen {
            return false;
        }
        inner.signal_seq = inner.signal_seq.wrapping_add(1);
        self.cvar.notify_all();
        true
    }

    #[inline]
    fn wake_stop(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.stop_seq = inner.stop_seq.wrapping_add(1);
        self.cvar.notify_all();
    }

    #[inline]
    fn wake_recheck(&self) {
        let _inner = self.inner.lock().unwrap();
        self.cvar.notify_all();
    }
}

/// Lock-free chunked directory of per-task [`TaskWaiter`] slots.
///
/// Lookup for task indices `< 16,384` requires zero mutexes (a single
/// `OnceLock::get` load), making inline task wakes under `LockLevel::WaitQueue`
/// fast and deadlock-free.
pub struct TaskWaiterTable {
    direct: Box<[OnceLock<Box<[TaskWaiter]>>]>,
    overflow: RwLock<HashMap<u32, Arc<TaskWaiter>>>,
    high_water_direct: AtomicUsize,
}

impl TaskWaiterTable {
    /// Construct a new empty waiter directory.
    pub fn new() -> Arc<Self> {
        let mut direct = Vec::with_capacity(DIRECT_WAITER_CHUNKS);
        for _ in 0..DIRECT_WAITER_CHUNKS {
            direct.push(OnceLock::new());
        }
        Arc::new(Self {
            direct: direct.into_boxed_slice(),
            overflow: RwLock::new(HashMap::new()),
            high_water_direct: AtomicUsize::new(0),
        })
    }

    /// Initialize/bind the waiter slot for a freshly spawned `handle`.
    pub(crate) fn bind_task(&self, handle: Handle<Task>) {
        debug_assert!(handle.is_valid());
        let idx = handle.index as usize;
        if idx < DIRECT_WAITER_LIMIT {
            let chunk_idx = idx >> WAITER_CHUNK_SHIFT;
            let offset = idx & WAITER_CHUNK_MASK;
            let chunk = self.direct[chunk_idx].get_or_init(|| {
                let mut v = Vec::with_capacity(WAITER_CHUNK_LEN);
                for _ in 0..WAITER_CHUNK_LEN {
                    v.push(TaskWaiter::new());
                }
                v.into_boxed_slice()
            });
            chunk[offset].bind(handle.generation);
            let needed = idx + 1;
            let mut cur = self.high_water_direct.load(Ordering::Relaxed);
            while needed > cur {
                match self.high_water_direct.compare_exchange_weak(
                    cur,
                    needed,
                    Ordering::Release,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => break,
                    Err(actual) => cur = actual,
                }
            }
        } else {
            let mut map = self.overflow.write().unwrap();
            let waiter = map
                .entry(handle.index)
                .or_insert_with(|| Arc::new(TaskWaiter::new()));
            waiter.bind(handle.generation);
        }
    }

    /// Unbind a task's waiter slot upon task exit.
    pub(crate) fn unbind_task(&self, handle: Handle<Task>) {
        let idx = handle.index as usize;
        if idx < DIRECT_WAITER_LIMIT {
            let chunk_idx = idx >> WAITER_CHUNK_SHIFT;
            let offset = idx & WAITER_CHUNK_MASK;
            if let Some(chunk) = self.direct[chunk_idx].get() {
                chunk[offset].unbind(handle.generation);
            }
        } else if let Some(waiter) = self.overflow.read().unwrap().get(&handle.index).cloned() {
            waiter.unbind(handle.generation);
        }
    }

    #[inline]
    fn with_waiter<R>(&self, index: u32, f: impl FnOnce(&TaskWaiter) -> R) -> Option<R> {
        let idx = index as usize;
        if idx < DIRECT_WAITER_LIMIT {
            let chunk_idx = idx >> WAITER_CHUNK_SHIFT;
            let offset = idx & WAITER_CHUNK_MASK;
            let chunk = self.direct[chunk_idx].get()?;
            Some(f(&chunk[offset]))
        } else {
            let waiter = self.overflow.read().unwrap().get(&index).cloned()?;
            Some(f(&waiter))
        }
    }

    /// Capture a [`WaitTicket`] before testing a wait condition or attaching to
    /// a wait queue.
    pub fn prepare_wait(&self, handle: Handle<Task>) -> WaitTicket {
        self.with_waiter(handle.index, TaskWaiter::prepare_wait)
            .expect("prepare_wait called on unbound task handle")
    }

    /// Wake a task for an explicit wait-queue or event completion.
    ///
    /// Safe to invoke inline while holding `LockLevel::WaitQueue` or any other
    /// kernel lock (acquires no `LockLevel` locks).
    #[inline]
    pub fn wake_event(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| w.wake_event(handle.generation))
            .unwrap_or(false)
    }

    /// Wake a task because an unblocked signal was queued for it.
    ///
    /// Safe to invoke while holding `LockLevel::ThreadGroupSignal`.
    #[inline]
    pub fn wake_signal(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| w.wake_signal(handle.generation))
            .unwrap_or(false)
    }

    /// Wake a specific task because a stop request targeted it.
    #[inline]
    pub fn wake_stop_task(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| {
            if w.generation.load(Ordering::Acquire) == handle.generation {
                w.wake_stop();
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
    }

    /// Wake a specific task to re-evaluate an armed deadline (e.g. after a
    /// `CLOCK_REALTIME` jump).
    #[inline]
    pub fn wake_clock_recheck(&self, handle: Handle<Task>) {
        let _ = self.with_waiter(handle.index, TaskWaiter::wake_recheck);
    }

    /// Wake all tasks currently blocked in [`WaitKind::Interruptible`] after a
    /// stop-the-world request has been published.
    ///
    /// Emits a `SeqCst` fence pairing with each waiting thread's `SeqCst` store
    /// to `in_interruptible_wait` (Dekker ordering) so no interruptible waiter
    /// can miss a concurrent stop request.
    pub(crate) fn wake_all_interruptible_for_stop(&self) {
        fence(Ordering::SeqCst);
        let limit = self.high_water_direct.load(Ordering::Acquire);
        let chunks = limit.div_ceil(WAITER_CHUNK_LEN);
        for chunk_idx in 0..chunks {
            if let Some(chunk) = self.direct[chunk_idx].get() {
                let end = (limit - chunk_idx * WAITER_CHUNK_LEN).min(WAITER_CHUNK_LEN);
                for slot in &chunk[..end] {
                    if slot.in_interruptible_wait.load(Ordering::Relaxed) {
                        slot.wake_stop();
                    }
                }
            }
        }
        let overflow = self.overflow.read().unwrap();
        for waiter in overflow.values() {
            if waiter.in_interruptible_wait.load(Ordering::Relaxed) {
                waiter.wake_stop();
            }
        }
    }

    /// Wake all interruptible waiters so they re-evaluate armed deadlines
    /// (e.g. after a `CLOCK_REALTIME` jump).
    pub fn wake_all_for_clock_change(&self) {
        fence(Ordering::SeqCst);
        let limit = self.high_water_direct.load(Ordering::Acquire);
        let chunks = limit.div_ceil(WAITER_CHUNK_LEN);
        for chunk_idx in 0..chunks {
            if let Some(chunk) = self.direct[chunk_idx].get() {
                let end = (limit - chunk_idx * WAITER_CHUNK_LEN).min(WAITER_CHUNK_LEN);
                for slot in &chunk[..end] {
                    if slot.in_interruptible_wait.load(Ordering::Relaxed) {
                        slot.wake_recheck();
                    }
                }
            }
        }
        let overflow = self.overflow.read().unwrap();
        for waiter in overflow.values() {
            if waiter.in_interruptible_wait.load(Ordering::Relaxed) {
                waiter.wake_recheck();
            }
        }
    }

    /// Returns `true` if `handle` is currently blocked in [`WaitKind::Interruptible`].
    #[inline]
    pub fn is_in_interruptible_wait(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| {
            w.generation.load(Ordering::Acquire) == handle.generation
                && w.in_interruptible_wait.load(Ordering::Acquire)
        })
        .unwrap_or(false)
    }

    /// Returns `true` if `handle` is currently blocked in [`WaitKind::Short`].
    #[inline]
    pub fn is_in_short_wait(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| {
            w.generation.load(Ordering::Acquire) == handle.generation
                && w.in_short_wait.load(Ordering::Acquire)
        })
        .unwrap_or(false)
    }

    /// Record whether `handle` is currently parked at a stop-the-world safe point.
    #[inline]
    pub(crate) fn set_parked_for_stop(&self, handle: Handle<Task>, parked: bool) {
        let _ = self.with_waiter(handle.index, |w| {
            if w.generation.load(Ordering::Acquire) == handle.generation {
                w.parked_for_stop.store(parked, Ordering::Release);
            }
        });
    }

    /// Returns `true` if `handle` is currently parked at a stop-the-world safe point.
    #[inline]
    pub fn is_parked_for_stop(&self, handle: Handle<Task>) -> bool {
        self.with_waiter(handle.index, |w| {
            w.generation.load(Ordering::Acquire) == handle.generation
                && w.parked_for_stop.load(Ordering::Acquire)
        })
        .unwrap_or(false)
    }

    /// Core wait engine shared by `wait_with_ticket` and `sleep_interruptible`.
    ///
    /// Goes offline for quiescence via `thread.go_offline()` (asserting zero
    /// kernel locks held!) while retaining `&PrivateOwner<Task>` so private-row
    /// ownership remains `OwnershipState::Running`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn block_wait(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: Option<WaitTicket>,
        kind: WaitKind,
        deadline: Option<Deadline>,
        clock_rebase: &ClockRebase,
        mut is_stop_requested: impl FnMut() -> bool,
        mut has_deliverable_signal: impl FnMut() -> bool,
    ) -> WaitResult {
        let handle = owner.handle();
        let _offline = thread.go_offline();

        let idx = handle.index as usize;
        if idx < DIRECT_WAITER_LIMIT {
            let chunk_idx = idx >> WAITER_CHUNK_SHIFT;
            let offset = idx & WAITER_CHUNK_MASK;
            let waiter = &self.direct[chunk_idx]
                .get()
                .expect("wait called on unbound task handle")[offset];
            Self::block_on_waiter(
                waiter,
                ticket,
                kind,
                deadline,
                clock_rebase,
                &mut is_stop_requested,
                &mut has_deliverable_signal,
            )
        } else {
            let waiter = self
                .overflow
                .read()
                .unwrap()
                .get(&handle.index)
                .cloned()
                .expect("wait called on unbound task handle");
            Self::block_on_waiter(
                &waiter,
                ticket,
                kind,
                deadline,
                clock_rebase,
                &mut is_stop_requested,
                &mut has_deliverable_signal,
            )
        }
    }

    fn block_on_waiter(
        waiter: &TaskWaiter,
        ticket: Option<WaitTicket>,
        kind: WaitKind,
        deadline: Option<Deadline>,
        clock_rebase: &ClockRebase,
        is_stop_requested: &mut dyn FnMut() -> bool,
        has_deliverable_signal: &mut dyn FnMut() -> bool,
    ) -> WaitResult {
        struct WaitFlagGuard<'a> {
            flag: &'a AtomicBool,
        }
        impl Drop for WaitFlagGuard<'_> {
            fn drop(&mut self) {
                self.flag.store(false, Ordering::Release);
            }
        }

        let flag = match kind {
            WaitKind::Interruptible => &waiter.in_interruptible_wait,
            WaitKind::Short => &waiter.in_short_wait,
        };
        // Release store + SeqCst fence pairs with `wake_signal` and
        // `wake_all_interruptible_for_stop` (Dekker total fence order on x86-64 and arm64).
        flag.store(true, Ordering::Release);
        fence(Ordering::SeqCst);
        let _flag_guard = WaitFlagGuard { flag };

        let mut guard = waiter.inner.lock().unwrap();
        loop {
            if let Some(t) = ticket
                && guard.event_seq != t.event_seq
            {
                return WaitResult::Woken;
            }

            if kind == WaitKind::Interruptible {
                if is_stop_requested() {
                    return WaitResult::InterruptedByStop;
                }
                if has_deliverable_signal() {
                    return WaitResult::InterruptedBySignal;
                }
            }

            if let Some(dl) = deadline {
                let rem = clock_rebase.remaining_nanos(dl);
                if rem == 0 {
                    return WaitResult::TimedOut;
                }
                let slice = Duration::from_nanos(rem.min(MAX_WAIT_SLICE_NANOS));
                let (new_guard, _) = waiter.cvar.wait_timeout(guard, slice).unwrap();
                guard = new_guard;
            } else {
                guard = waiter.cvar.wait(guard).unwrap();
            }
        }
    }
}
