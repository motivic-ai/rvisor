//! Sharded futex bucket table and robust futex list cleanup.
//!
//! # Locking Rules
//! - Each bucket sits at [`LockLevel::FutexBucket`] (140), cache-line-padded
//!   via `LockColumn::add_padded_lock_column`.
//! - Requeue across two distinct buckets acquires both locks in **strictly
//!   ascending bucket-index order** via [`LockColumn::try_write_pair_checked`]
//!   (enforced at runtime by `rvisor-kernel-table`'s `SameLevelAscendingIndex`
//!   policy). Same-bucket requeue acquires the single bucket lock once.
//! - [`GuestFutexMemory`] non-faulting atomic word loads and CAS run strictly
//!   under [`LockLevel::FutexBucket`] (permitted by
//!   [`LockLevel::allows_nonfaulting_guest_access`]). Whenever [`FutexMemError::WouldFault`]
//!   is returned, the bucket lock is **always dropped first** before returning
//!   [`FutexError::WouldFault`] so the caller can fault the page in outside ALL
//!   kernel locks and retry.
//! - Blocking (`futex_wait` / `futex_wait_bitset`) always drops the bucket lock
//!   before calling [`crate::tables::TaskTables::wait_with_ticket`] (`WaitKind::Interruptible`).

mod pi;
mod requeue;
mod robust;
mod types;
mod wait;

use core::sync::atomic::{AtomicU32, Ordering};

use rvisor_kernel_core::kind::Task;
use rvisor_kernel_core::{HostError, LockLevel};
use rvisor_kernel_table::{
    AtomicColumn, ContainerGuardedColumn, GuardedColumn, Handle, ListHead, ListLinks, LockColumn,
    OwnerColumn, RegisteredThread, RowWriteGuard, Table, TableConfig, TableSet,
};

use types::FutexWaiterState;

pub use types::{
    DEFAULT_FUTEX_BUCKETS, FUTEX_BITSET_MATCH_ANY, FUTEX_CLOCK_REALTIME, FUTEX_CMD_MASK,
    FUTEX_CMP_REQUEUE, FUTEX_LOCK_PI, FUTEX_OP_ADD, FUTEX_OP_ANDN, FUTEX_OP_CMP_EQ,
    FUTEX_OP_CMP_GE, FUTEX_OP_CMP_GT, FUTEX_OP_CMP_LE, FUTEX_OP_CMP_LT, FUTEX_OP_CMP_NE,
    FUTEX_OP_OPARG_SHIFT, FUTEX_OP_OR, FUTEX_OP_SET, FUTEX_OP_XOR, FUTEX_OWNER_DIED,
    FUTEX_PRIVATE_FLAG, FUTEX_REQUEUE, FUTEX_TID_MASK, FUTEX_TRYLOCK_PI, FUTEX_UNLOCK_PI,
    FUTEX_WAIT, FUTEX_WAIT_BITSET, FUTEX_WAITERS, FUTEX_WAKE, FUTEX_WAKE_BITSET, FUTEX_WAKE_OP,
    FutexBucketKind, FutexError, FutexKey, FutexMemError, FutexRequeueResult, FutexWaiterKind,
    GuestFutexMemory, PiLockBegin, ROBUST_LIST_HEAD_SIZE, ROBUST_LIST_LIMIT, RobustListExitReport,
    RobustListState, futex_wake_op_val3,
};

// ============================================================================
// Sharded Columnar FutexTable
// ============================================================================

/// Sharded columnar futex bucket table at [`LockLevel::FutexBucket`] (140).
pub struct FutexTable {
    buckets: Table<FutexBucketKind>,
    bucket_lock: LockColumn<FutexBucketKind>,
    bucket_head: GuardedColumn<FutexBucketKind, ListHead<FutexWaiterKind>>,
    bucket_handles: Box<[Handle<FutexBucketKind>]>,
    bucket_mask: usize,

    waiters: Table<FutexWaiterKind>,
    waiter_owner: OwnerColumn<FutexWaiterKind, FutexBucketKind>,
    waiter_links:
        ContainerGuardedColumn<FutexBucketKind, FutexWaiterKind, ListLinks<FutexWaiterKind>>,
    waiter_state: ContainerGuardedColumn<FutexBucketKind, FutexWaiterKind, FutexWaiterState>,
    waiter_woken: AtomicColumn<FutexWaiterKind, AtomicU32>,
}

impl FutexTable {
    /// Construct a [`FutexTable`] inside `table_set` with [`DEFAULT_FUTEX_BUCKETS`]
    /// (256) cache-line-padded hash buckets.
    pub fn new(table_set: &TableSet, config: TableConfig) -> Result<Self, HostError> {
        Self::with_buckets(table_set, config, DEFAULT_FUTEX_BUCKETS)
    }

    /// Construct a [`FutexTable`] inside `table_set` with an explicit power-of-two
    /// `num_buckets` (e.g., 256 or 1024).
    pub fn with_buckets(
        table_set: &TableSet,
        config: TableConfig,
        num_buckets: usize,
    ) -> Result<Self, HostError> {
        assert!(
            num_buckets.is_power_of_two() && num_buckets > 0,
            "FutexTable num_buckets must be a non-zero power of two"
        );

        let buckets = table_set.create_table::<FutexBucketKind>(config);
        let bucket_lock = buckets.add_padded_lock_column(LockLevel::FutexBucket)?;
        let bucket_head =
            buckets.add_guarded_column::<ListHead<FutexWaiterKind>>(bucket_lock.domain())?;

        let waiters = table_set.create_table::<FutexWaiterKind>(config);
        let waiter_owner = waiters.add_owner_column(&bucket_lock)?;
        let waiter_links = waiters
            .add_container_guarded_column::<FutexBucketKind, ListLinks<FutexWaiterKind>>(
                &bucket_lock,
            )?;
        let waiter_state = waiters
            .add_container_guarded_column::<FutexBucketKind, FutexWaiterState>(&bucket_lock)?;
        let waiter_woken = waiters.add_atomic_column::<AtomicU32>()?;

        // Pre-allocate fixed power-of-two bucket rows using a short-lived
        // registration so `FutexTable::new` requires no caller RegisteredThread.
        let mut tmp_thread = table_set.quiescence().register();
        let mut handles = Vec::with_capacity(num_buckets);
        for _ in 0..num_buckets {
            let mut draft = buckets.alloc_draft(&tmp_thread)?;
            bucket_head.init(&mut draft, ListHead::empty());
            handles.push(draft.publish());
        }
        buckets.flush_for_snapshot(&mut tmp_thread);
        drop(tmp_thread);

        Ok(Self {
            buckets,
            bucket_lock,
            bucket_head,
            bucket_handles: handles.into_boxed_slice(),
            bucket_mask: num_buckets - 1,
            waiters,
            waiter_owner,
            waiter_links,
            waiter_state,
            waiter_woken,
        })
    }

    /// Number of sharded buckets in this table (power of two).
    #[inline]
    pub fn bucket_count(&self) -> usize {
        self.bucket_handles.len()
    }

    /// Compute the bucket index (`0..self.bucket_count()`) for `key`.
    #[inline]
    pub fn bucket_index(&self, key: FutexKey) -> usize {
        (key.hash_u64() as usize) & self.bucket_mask
    }

    /// Current number of live waiter rows across all buckets (diagnostics/tests).
    #[inline]
    pub fn live_waiter_count(&self) -> usize {
        self.waiters.stats().live_rows
    }

    /// Waiters queued on `key` (diagnostics/tests). Unlike [`Self::live_waiter_count`],
    /// which counts a waiter row from its allocation, a waiter counts here only once it
    /// has checked the futex word and enqueued.
    pub fn queued_waiters(&self, key: FutexKey) -> usize {
        let guard = self.lock_bucket(self.bucket_index(key));
        let mut cur = guard.read(&self.bucket_head).head;
        let mut n = 0;
        while cur.is_valid() {
            let next = self
                .waiter_links
                .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if self
                .waiter_state
                .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                .is_ok_and(|st| st.matches_key(key))
            {
                n += 1;
            }
            cur = next;
        }
        n
    }

    /// Flush waiter table magazines/limbo lists for snapshot safe points.
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        self.waiters.flush_for_snapshot(thread);
        self.buckets.flush_for_snapshot(thread);
    }

    #[inline]
    fn lock_bucket(&self, bucket_idx: usize) -> RowWriteGuard<'_, FutexBucketKind> {
        let h = self.bucket_handles[bucket_idx];
        self.bucket_lock
            .write(&self.buckets, h)
            .expect("pre-allocated futex bucket must stay live")
    }

    #[inline]
    fn is_waiter_woken(&self, waiter: Handle<FutexWaiterKind>) -> bool {
        self.waiter_woken
            .get_guarded(&self.waiters, waiter)
            .is_some_and(|w| w.load(Ordering::Acquire) != 0)
    }

    /// Inspect waiters matching `key` in a locked bucket, returning `(has_ordinary, has_pi)`.
    fn bucket_key_waiter_kinds(
        &self,
        guard: &RowWriteGuard<'_, FutexBucketKind>,
        key: FutexKey,
    ) -> (bool, bool) {
        let mut cur = guard.read(&self.bucket_head).head;
        let mut has_ordinary = false;
        let mut has_pi = false;
        while cur.is_valid() {
            let next = self
                .waiter_links
                .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(st) =
                self.waiter_state
                    .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                && st.matches_key(key)
            {
                if st.is_pi() {
                    has_pi = true;
                } else {
                    has_ordinary = true;
                }
                if has_ordinary && has_pi {
                    break;
                }
            }
            cur = next;
        }
        (has_ordinary, has_pi)
    }

    /// Unqueue `waiter` from whichever bucket currently owns it (retrying if a
    /// concurrent `futex_cmp_requeue` migrates it to another bucket), and free
    /// the waiter row.
    ///
    /// Returns `(was_woken_by_waker, final_key_if_unqueued_by_self)`.
    fn unqueue_waiter(
        &self,
        waiter: Handle<FutexWaiterKind>,
        thread: &RegisteredThread,
    ) -> (bool, Option<FutexKey>) {
        loop {
            let owner_bucket = self.waiter_owner.owner_of(&self.waiters, waiter);
            match owner_bucket {
                None => {
                    let woken = self.is_waiter_woken(waiter);
                    let _ = self.waiters.free(thread, waiter);
                    return (woken, None);
                }
                Some(b) if !b.is_valid() => {
                    // Wake paths ALWAYS unlink (`remove_container`) FIRST and then store
                    // `waiter_woken = 1` (`Release`) under the bucket lock. If `waiter_woken`
                    // is still `0`, `waiter` is either transiently detached mid-requeue
                    // (between `remove_container` and `push_back_container`) or between
                    // `remove_container` and `waiter_woken = 1` on a wake path — NEVER free
                    // it until `waiter_woken == 1` or it re-attaches to its destination bucket!
                    if self.is_waiter_woken(waiter) {
                        let _ = self.waiters.free(thread, waiter);
                        return (true, None);
                    }
                    core::hint::spin_loop();
                    continue;
                }
                Some(bucket_h) => {
                    let Some(mut guard) = self.bucket_lock.write(&self.buckets, bucket_h) else {
                        continue;
                    };
                    // Re-verify owner after acquiring bucket lock: a concurrent
                    // requeue or wake may have moved or removed it!
                    if self.waiter_owner.owner_of(&self.waiters, waiter) != Some(bucket_h) {
                        drop(guard);
                        continue;
                    }
                    let final_key = self
                        .waiter_state
                        .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, waiter)
                        .ok()
                        .map(FutexWaiterState::key);
                    let mut list = *guard.read(&self.bucket_head);
                    list.remove_container(
                        &mut guard,
                        &self.waiter_owner,
                        &self.waiters,
                        &self.waiter_links,
                        waiter,
                    );
                    *guard.write(&self.bucket_head) = list;
                    drop(guard);
                    let _ = self.waiters.free(thread, waiter);
                    return (false, final_key);
                }
            }
        }
    }

    fn wake_in_locked_bucket(
        &self,
        guard: &mut RowWriteGuard<'_, FutexBucketKind>,
        key: FutexKey,
        max_wake: u32,
        bitset: u32,
        to_wake: &mut Vec<Handle<Task>>,
    ) -> u32 {
        let mut list = *guard.read(&self.bucket_head);
        let mut cur = list.head;
        let mut woken = 0u32;

        while cur.is_valid() && woken < max_wake {
            let next = self
                .waiter_links
                .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                .map_or(Handle::INVALID, |l| l.next);

            if let Ok(st) =
                self.waiter_state
                    .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                && st.matches_key(key)
                && !st.is_pi()
                && (st.bitset & bitset) != 0
            {
                let task = st.task;
                // Unlink BEFORE publishing `waiter_woken = 1` (`Release`) so
                // `unqueue_waiter` never frees `cur` before `remove_container` finishes.
                list.remove_container(
                    guard,
                    &self.waiter_owner,
                    &self.waiters,
                    &self.waiter_links,
                    cur,
                );
                if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, cur) {
                    flag.store(1, Ordering::Release);
                }
                to_wake.push(task);
                woken += 1;
            }

            cur = next;
        }

        *guard.write(&self.bucket_head) = list;
        woken
    }
}
