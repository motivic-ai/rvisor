//! Quiescence / epoch reclamation, thread lifecycle, offline transitions, and
//! thread parking hooks.
//!
//! # Contract
//! - Every thread that accesses tables registers with a [`QuiescenceDomain`]
//!   and receives a [`RegisteredThread`] RAII drop guard.
//! - A thread is **online** while executing warden code and **offline** while
//!   running guest code, blocked, or parked.
//! - Lock-free borrows from `atomic` and `frozen` columns take an [`OnlinePin`]
//!   borrowed from `&RegisteredThread`. Going offline (`go_offline`) or passing
//!   a quiescent point (`quiesce`) requires `&mut RegisteredThread`, statically
//!   preventing any table borrow from surviving a blocking or quiescent point.
//! - Slot reuse and chunk unmapping wait until every online thread has passed a
//!   quiescent point strictly after the retirement epoch (`safe_epoch >= retire_epoch`).
//!   Offline and parked threads do **not** block quiescence.

use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering, fence};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::plain::CachePadded;

/// Maximum number of concurrently registered threads per [`QuiescenceDomain`].
pub const MAX_REGISTERED_THREADS: usize = 256;

/// Per-thread quiescence state, aligned to 128 bytes to eliminate false sharing
/// across both x86-64 (64B lines + adjacent-line prefetch) and arm64 (128B lines).
#[repr(C, align(128))]
struct ThreadSlot {
    /// Whether this slot is currently claimed by a live [`RegisteredThread`].
    active: AtomicBool,
    /// Encoded online/epoch word:
    /// - `LSB == 0`: OFFLINE (guest execution / blocked / parked)
    /// - `LSB == 1`: ONLINE at epoch `word >> 1`
    epoch_and_online: AtomicU64,
    /// Set by a coordinator requesting this thread to park at a safe point.
    park_requested: AtomicBool,
    /// `true` while this thread is parked inside a park hook / stop-the-world.
    parked: AtomicBool,
}

impl ThreadSlot {
    const fn new() -> Self {
        Self {
            active: AtomicBool::new(false),
            epoch_and_online: AtomicU64::new(0),
            park_requested: AtomicBool::new(false),
            parked: AtomicBool::new(false),
        }
    }
}

/// Shared quiescence / epoch-reclamation coordinator for a kernel or table set.
pub struct QuiescenceDomain {
    /// Monotonically increasing 64-bit global epoch (starts at 1; never wraps).
    /// Isolated on its own cache line so readers never false-share with `safe_epoch`
    /// or `coord`.
    global_epoch: CachePadded<AtomicU64>,
    /// Highest epoch for which all online threads have passed a quiescent point
    /// strictly after it. Any retirement with `retire_epoch <= safe_epoch` is
    /// safe to reclaim.
    safe_epoch: CachePadded<AtomicU64>,
    /// Global stop-the-world / park request broadcast flag (fast check).
    global_park_requested: CachePadded<AtomicBool>,
    /// High-water mark of allocated thread slot indices (`<= MAX_REGISTERED_THREADS`)
    /// so epoch scans only inspect slots that have actually been used.
    high_water_slots: AtomicUsize,
    /// Fixed table of cache-line-isolated thread slots.
    slots: Box<[ThreadSlot]>,
    /// Serializes slot allocation, epoch advance scans, and park notifications.
    coord: Mutex<CoordState>,
    /// Signaled whenever a thread enters or leaves a parked state.
    park_cv: Condvar,
}

struct CoordState {
    registered_count: usize,
    park_generation: u64,
    /// Active read-only snapshot epoch pins (`QuiescenceDomain::pin_for_snapshot`),
    /// preventing limbo slot reuse and chunk unmapping while a safe `&self`
    /// snapshot read is inspecting live rows.
    snapshot_pin_epochs: Vec<u64>,
}

/// RAII quiescence pin held during `&self` snapshot reads (`dump_full`,
/// `dump_dirty_delta*`, `dirty_pages_for_snapshot`).
///
/// Prevents any row that was live (odd generation) when observed from being
/// reclaimed from limbo, zero-initialized, reallocated into a `DraftSlot`, or
/// having its backing chunk unmapped until the snapshot read finishes.
pub(crate) struct SnapshotEpochPin<'a> {
    domain: &'a QuiescenceDomain,
    epoch: u64,
}

impl Drop for SnapshotEpochPin<'_> {
    fn drop(&mut self) {
        let mut coord = self.domain.coord.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = coord
            .snapshot_pin_epochs
            .iter()
            .rposition(|&e| e == self.epoch)
        {
            coord.snapshot_pin_epochs.swap_remove(pos);
        }
    }
}

impl QuiescenceDomain {
    /// Create a new [`QuiescenceDomain`].
    pub fn new() -> Arc<Self> {
        let mut slots = Vec::with_capacity(MAX_REGISTERED_THREADS);
        for _ in 0..MAX_REGISTERED_THREADS {
            slots.push(ThreadSlot::new());
        }
        Arc::new(Self {
            global_epoch: CachePadded::new(AtomicU64::new(1)),
            safe_epoch: CachePadded::new(AtomicU64::new(0)),
            global_park_requested: CachePadded::new(AtomicBool::new(false)),
            high_water_slots: AtomicUsize::new(0),
            slots: slots.into_boxed_slice(),
            coord: Mutex::new(CoordState {
                registered_count: 0,
                park_generation: 0,
                snapshot_pin_epochs: Vec::new(),
            }),
            park_cv: Condvar::new(),
        })
    }

    /// Pin the current epoch for a read-only snapshot pass without consuming a
    /// `RegisteredThread` slot.
    pub(crate) fn pin_for_snapshot(&self) -> SnapshotEpochPin<'_> {
        let epoch = {
            let mut coord = self.coord.lock().unwrap_or_else(|e| e.into_inner());
            let e = self.global_epoch.load(Ordering::Acquire);
            coord.snapshot_pin_epochs.push(e);
            e
        };
        // Dekker barrier: guarantees subsequent table/header reads happen-after
        // recording the snapshot pin at `epoch`.
        fence(Ordering::SeqCst);
        SnapshotEpochPin {
            domain: self,
            epoch,
        }
    }

    /// Register the calling thread with this domain.
    ///
    /// The returned [`RegisteredThread`] starts **online** and automatically
    /// deregisters when dropped.
    pub fn register(self: &Arc<Self>) -> RegisteredThread {
        let mut guard = self.coord.lock().unwrap();
        let slot_id = self
            .slots
            .iter()
            .position(|s| !s.active.load(Ordering::Relaxed))
            .expect("QuiescenceDomain: exceeded MAX_REGISTERED_THREADS");

        let slot = &self.slots[slot_id];
        slot.park_requested.store(
            self.global_park_requested.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        slot.parked.store(false, Ordering::Relaxed);
        let e = self.global_epoch.load(Ordering::Relaxed);
        slot.epoch_and_online.store((e << 1) | 1, Ordering::Relaxed);
        slot.active.store(true, Ordering::Release);
        let needed = slot_id + 1;
        if needed > self.high_water_slots.load(Ordering::Relaxed) {
            self.high_water_slots.store(needed, Ordering::Release);
        }
        guard.registered_count += 1;
        drop(guard);

        // Dekker barrier: guarantees subsequent table reads happen-after
        // publishing online status at `e`.
        fence(Ordering::SeqCst);

        RegisteredThread {
            domain: Arc::clone(self),
            slot_id,
            local_epoch: e,
            online: true,
        }
    }

    /// Current global epoch (used to stamp newly retired items).
    ///
    /// Callers retiring an item must publish the unlinking/free (e.g., even
    /// header store) followed by `fence(Ordering::SeqCst)` before calling
    /// `retire_epoch()` — [`Self::capture_retire_epoch`] performs both.
    #[inline]
    pub fn current_epoch(&self) -> u64 {
        self.global_epoch.load(Ordering::Acquire)
    }

    /// Emit a `SeqCst` fence and return the epoch stamp for a newly retired
    /// slot or chunk whose unlinking store has just completed.
    #[inline]
    pub fn capture_retire_epoch(&self) -> u64 {
        fence(Ordering::SeqCst);
        self.global_epoch.load(Ordering::Relaxed)
    }

    /// Return the current global epoch assuming the caller just executed a
    /// `SeqCst` atomic operation (e.g., `Table::free`'s `SeqCst` CAS) that
    /// already orders the unlinking write before this load.
    #[inline]
    pub(crate) fn current_epoch_after_seqcst(&self) -> u64 {
        self.global_epoch.load(Ordering::Relaxed)
    }

    /// Highest epoch currently proven safe to reclaim.
    #[inline]
    pub fn safe_epoch(&self) -> u64 {
        self.safe_epoch.load(Ordering::Acquire)
    }

    /// Number of currently registered threads.
    pub fn registered_threads(&self) -> usize {
        self.coord.lock().unwrap().registered_count
    }

    /// Attempt to advance the global epoch and update [`Self::safe_epoch`].
    ///
    /// Returns the newly observed `safe_epoch`.
    pub fn try_advance(&self) -> u64 {
        let Ok(coord) = self.coord.try_lock() else {
            return self.safe_epoch.load(Ordering::Acquire);
        };
        self.try_advance_locked(&coord)
    }

    /// Blocking version of [`Self::try_advance`] that acquires the coordinator
    /// lock so concurrent callers do not skip a scan.
    pub fn advance(&self) -> u64 {
        let coord = self.coord.lock().unwrap();
        self.try_advance_locked(&coord)
    }

    fn try_advance_locked(&self, coord: &CoordState) -> u64 {
        // Order any prior retirement visibility before scanning thread epochs.
        fence(Ordering::SeqCst);

        let cur = self.global_epoch.load(Ordering::Relaxed);
        let (mut min_online, mut any_online) = self.scan_min_online(cur);
        for &ep in &coord.snapshot_pin_epochs {
            any_online = true;
            if ep < min_online {
                min_online = ep;
            }
        }

        // Every online thread is at >= min_online, so everything retired at
        // epochs strictly less than `min_online` is now safe to reclaim.
        if min_online > 0 {
            let candidate_safe = min_online - 1;
            let prev_safe = self.safe_epoch.load(Ordering::Relaxed);
            if candidate_safe > prev_safe {
                self.safe_epoch.store(candidate_safe, Ordering::Release);
            }
        }

        // If every online thread has caught up to `cur` (or all threads are
        // offline), bump `global_epoch` to `cur + 1`.
        if !any_online || min_online >= cur {
            let next = cur + 1;
            self.global_epoch.store(next, Ordering::SeqCst);
            if !any_online {
                // Re-scan after bumping `global_epoch`: if still zero threads
                // are online, then `cur` itself is immediately safe!
                fence(Ordering::SeqCst);
                let (min2, any2) = self.scan_min_online(next);
                let safe2 = if !any2 { cur } else { min2.saturating_sub(1) };
                let prev = self.safe_epoch.load(Ordering::Relaxed);
                if safe2 > prev {
                    self.safe_epoch.store(safe2, Ordering::Release);
                }
            }
        }

        self.safe_epoch.load(Ordering::Acquire)
    }

    /// Scan all active thread slots and return `(min_online_epoch, any_online)`.
    fn scan_min_online(&self, current_global: u64) -> (u64, bool) {
        let mut min_epoch = current_global;
        let mut any_online = false;
        let bound = self.high_water_slots.load(Ordering::Acquire);

        for slot in &self.slots[..bound] {
            if !slot.active.load(Ordering::Acquire) {
                continue;
            }
            let word = slot.epoch_and_online.load(Ordering::Acquire);
            if (word & 1) == 1 {
                any_online = true;
                let ep = word >> 1;
                if ep < min_epoch {
                    min_epoch = ep;
                }
            }
        }

        (min_epoch, any_online)
    }

    /// Wait until every online thread has passed a quiescent point strictly
    /// after `target_epoch`.
    ///
    /// The caller itself must either NOT be registered or must pass its own
    /// `&mut RegisteredThread` to [`RegisteredThread::synchronize`] so it does
    /// not deadlock waiting on itself!
    pub fn wait_until_safe(&self, target_epoch: u64) {
        while self.advance() < target_epoch {
            std::thread::yield_now();
        }
    }

    /// Request all registered threads to park at their next safe point (e.g.,
    /// for a snapshot / live upgrade pause).
    pub fn request_park_all(&self) {
        let mut coord = self.coord.lock().unwrap();
        coord.park_generation = coord.park_generation.wrapping_add(1);
        self.global_park_requested.store(true, Ordering::Release);
        for slot in &self.slots {
            if slot.active.load(Ordering::Acquire) {
                slot.park_requested.store(true, Ordering::Release);
            }
        }
    }

    /// Clear a previous [`Self::request_park_all`] and wake all parked threads.
    pub fn unpark_all(&self) {
        let mut coord = self.coord.lock().unwrap();
        coord.park_generation = coord.park_generation.wrapping_add(1);
        self.global_park_requested.store(false, Ordering::Release);
        for slot in &self.slots {
            slot.park_requested.store(false, Ordering::Release);
        }
        self.park_cv.notify_all();
    }

    /// Returns `true` if a global park / stop-the-world request is currently active.
    #[inline]
    pub fn is_park_requested(&self) -> bool {
        self.global_park_requested.load(Ordering::Acquire)
    }

    /// Wait until every registered thread (excluding `caller`, if supplied) has
    /// entered [`RegisteredThread::park_with`] (with its `on_park` hook
    /// finished), up to `timeout`.
    pub fn wait_all_parked(&self, caller: Option<&RegisteredThread>, timeout: Duration) -> bool {
        let caller_id = caller.map(|t| t.slot_id);
        let deadline = Instant::now() + timeout;
        let mut guard = self.coord.lock().unwrap();
        loop {
            let mut all_ready = true;
            for (idx, slot) in self.slots.iter().enumerate() {
                if Some(idx) == caller_id {
                    continue;
                }
                if !slot.active.load(Ordering::Acquire) {
                    continue;
                }
                if !slot.parked.load(Ordering::Acquire) {
                    all_ready = false;
                    break;
                }
            }
            if all_ready {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (new_guard, _) = self
                .park_cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = new_guard;
        }
    }

    /// Wait until every registered thread (excluding `caller`, if supplied) is
    /// either parked or offline, up to `timeout`.
    ///
    /// Returns `true` if all other registered threads reached a parked/offline
    /// safe point before `timeout` elapsed.
    pub fn wait_all_parked_or_offline(
        &self,
        caller: Option<&RegisteredThread>,
        timeout: Duration,
    ) -> bool {
        let caller_id = caller.map(|t| t.slot_id);
        let deadline = Instant::now() + timeout;
        let mut guard = self.coord.lock().unwrap();
        loop {
            let mut all_ready = true;
            for (idx, slot) in self.slots.iter().enumerate() {
                if Some(idx) == caller_id {
                    continue;
                }
                if !slot.active.load(Ordering::Acquire) {
                    continue;
                }
                let word = slot.epoch_and_online.load(Ordering::Acquire);
                let is_offline = (word & 1) == 0;
                let is_parked = slot.parked.load(Ordering::Acquire);
                if !is_offline && !is_parked {
                    all_ready = false;
                    break;
                }
            }
            if all_ready {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (new_guard, _) = self
                .park_cv
                .wait_timeout(guard, deadline.saturating_duration_since(now))
                .unwrap();
            guard = new_guard;
        }
    }
}

/// Proof that the current thread is online in a [`QuiescenceDomain`] and has
/// not passed a quiescent point while this pin is held.
///
/// Borrowed from `&RegisteredThread`, so Rust's borrow checker statically
/// forbids calling [`RegisteredThread::quiesce`] or
/// [`RegisteredThread::go_offline`] while any lock-free table borrow (`&A` or
/// `&T`) derived from this pin is still alive.
#[derive(Copy, Clone)]
pub struct OnlinePin<'a> {
    domain: &'a QuiescenceDomain,
}

impl<'a> OnlinePin<'a> {
    /// The [`QuiescenceDomain`] this pin belongs to.
    #[inline]
    pub fn domain(&self) -> &'a QuiescenceDomain {
        self.domain
    }
}

/// RAII thread registration guard for a [`QuiescenceDomain`].
///
/// Deregisters automatically on drop (marking the thread offline so remaining
/// threads are never blocked).
pub struct RegisteredThread {
    domain: Arc<QuiescenceDomain>,
    slot_id: usize,
    local_epoch: u64,
    online: bool,
}

impl RegisteredThread {
    /// The domain this thread is registered with.
    #[inline]
    pub fn domain(&self) -> &Arc<QuiescenceDomain> {
        &self.domain
    }

    /// Unique slot ID (`0..MAX_REGISTERED_THREADS`) used to index per-thread
    /// magazines and deferred state with zero contention.
    #[inline]
    pub fn slot_id(&self) -> usize {
        self.slot_id
    }

    /// Returns `true` if this thread is currently online.
    #[inline]
    pub fn is_online(&self) -> bool {
        self.online
    }

    /// Obtain a zero-cost [`OnlinePin`] for lock-free table reads.
    ///
    /// Panics if the thread is currently offline.
    #[inline]
    pub fn pin(&self) -> OnlinePin<'_> {
        debug_assert!(
            self.online,
            "RegisteredThread::pin called while thread is offline"
        );
        OnlinePin {
            domain: &self.domain,
        }
    }

    /// Record a quiescent point: the thread holds no lock-free table borrows
    /// (enforced statically by `&mut self`).
    ///
    /// Fast path when `global_epoch` has not advanced: a single relaxed load.
    #[inline]
    pub fn quiesce(&mut self) {
        debug_assert_eq!(
            crate::lock::held_lock_count(),
            0,
            "RegisteredThread::quiesce called while holding kernel lock guards"
        );
        if !self.online {
            return;
        }
        let e = self.domain.global_epoch.load(Ordering::Relaxed);
        if e != self.local_epoch {
            self.local_epoch = e;
            // Release orders prior table reads before publishing the new epoch;
            // SeqCst fence orders subsequent reads after it.
            self.domain.slots[self.slot_id]
                .epoch_and_online
                .store((e << 1) | 1, Ordering::Release);
            fence(Ordering::SeqCst);
        }
    }

    /// Pass a quiescent point AND try to advance the domain's epoch.
    ///
    /// If advancing bumps `global_epoch`, this thread immediately advances its
    /// own slot too (since it holds no borrows right now), allowing single-
    /// threaded or otherwise-offline reclamation in one step.
    pub fn quiesce_and_advance(&mut self) -> u64 {
        self.quiesce();
        let _ = self.domain.advance();
        self.quiesce();
        self.domain.advance()
    }

    /// Block until every online thread has passed a quiescent point strictly
    /// after `target_epoch`, keeping this thread quiescent while waiting.
    pub fn synchronize(&mut self, target_epoch: u64) {
        while self.quiesce_and_advance() < target_epoch {
            std::thread::yield_now();
        }
    }

    /// Mark this thread **offline** (for running guest code, blocking, or
    /// parking). While offline, this thread does **not** block quiescence
    /// advancement or slot reuse.
    ///
    /// Note: going offline for quiescence does **not** relinquish a task's
    /// private-row ownership (`OwnershipWord` stays `Running` across guest
    /// execution).
    ///
    /// Returns an [`OfflineGuard`] that automatically brings the thread back
    /// online on drop.
    #[inline]
    pub fn go_offline(&mut self) -> OfflineGuard<'_> {
        debug_assert!(self.online, "thread is already offline");
        assert_eq!(
            crate::lock::held_lock_count(),
            0,
            "RegisteredThread::go_offline called while holding kernel lock guards"
        );
        self.online = false;
        self.domain.slots[self.slot_id]
            .epoch_and_online
            .store(0, Ordering::Release);
        OfflineGuard { thread: self }
    }

    /// Execute `f` while marked offline (e.g., entering guest vCPU run or a
    /// blocking wait), returning online automatically even on panic.
    #[inline]
    pub fn while_offline<R>(&mut self, f: impl FnOnce() -> R) -> R {
        let _guard = self.go_offline();
        f()
    }

    /// Returns `true` if a stop-the-world / park request is pending for this
    /// thread.
    #[inline]
    pub fn is_park_requested(&self) -> bool {
        self.domain.global_park_requested.load(Ordering::Relaxed)
            || self.domain.slots[self.slot_id]
                .park_requested
                .load(Ordering::Acquire)
    }

    /// Check for a pending park request and, if set, invoke `on_park` while
    /// parked (and offline for quiescence), then wait until
    /// [`QuiescenceDomain::unpark_all`] releases the stop.
    ///
    /// Returns `true` if the thread parked.
    pub fn park_if_requested(&mut self, on_park: impl FnOnce()) -> bool {
        if !self.is_park_requested() {
            return false;
        }
        self.park_with(on_park);
        true
    }

    /// Park this thread (marking it offline + parked), invoke `on_park` (e.g.
    /// to release private-row `OwnershipWord` to `Parked` or flush magazines),
    /// notify waiters, and wait until the park request clears.
    pub fn park_with(&mut self, on_park: impl FnOnce()) {
        on_park();
        let domain = Arc::clone(&self.domain);
        let slot_id = self.slot_id;
        let _offline = self.go_offline();

        let slot = &domain.slots[slot_id];
        {
            let mut guard = domain.coord.lock().unwrap();
            slot.parked.store(true, Ordering::Release);
            domain.park_cv.notify_all();
            while slot.park_requested.load(Ordering::Acquire)
                || domain.global_park_requested.load(Ordering::Acquire)
            {
                guard = domain.park_cv.wait(guard).unwrap();
            }
            slot.parked.store(false, Ordering::Release);
            domain.park_cv.notify_all();
        }
    }

    #[inline]
    fn come_online(&mut self) {
        let e = self.domain.global_epoch.load(Ordering::Relaxed);
        self.local_epoch = e;
        self.domain.slots[self.slot_id]
            .epoch_and_online
            .store((e << 1) | 1, Ordering::Relaxed);
        fence(Ordering::SeqCst);
        self.online = true;
    }
}

impl Drop for RegisteredThread {
    fn drop(&mut self) {
        let slot = &self.domain.slots[self.slot_id];
        slot.epoch_and_online.store(0, Ordering::Release);
        slot.parked.store(false, Ordering::Release);
        slot.park_requested.store(false, Ordering::Release);
        {
            let mut coord = self.domain.coord.lock().unwrap_or_else(|e| e.into_inner());
            slot.active.store(false, Ordering::Release);
            coord.registered_count = coord.registered_count.saturating_sub(1);
            self.domain.park_cv.notify_all();
        }
    }
}

/// RAII guard returned by [`RegisteredThread::go_offline`].
///
/// Brings the thread back online on drop.
pub struct OfflineGuard<'a> {
    thread: &'a mut RegisteredThread,
}

impl Drop for OfflineGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.thread.come_online();
    }
}
