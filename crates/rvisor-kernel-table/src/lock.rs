//! Lock primitives, [`LockLevel`] order enforcement, and guard tokens.
//!
//! # Design
//! - [`RowLock`] is a compact 4-byte (`AtomicU32`) reader-writer lock supporting
//!   shared read, exclusive write, and atomic exclusive-to-shared `downgrade()`,
//!   using a portable sharded parking table on contention (zero OS calls,
//!   100% Rule H1 compliant).
//! - Lock order is enforced against [`rvisor_kernel_core::LockLevel`] via a
//!   zero-allocation per-thread held-lock table (`MAX_HELD_LOCKS = 16`).
//! - Guards carry independent tokens rather than borrowing outer guards, so an
//!   outer lock may be released while retaining an inner lock (e.g., releasing
//!   `AddressSpaceMapping` while retaining `AddressSpaceActive`).
//! - Three guard forms are supported across [`GlobalLock`], [`ShardedLock`],
//!   and per-row [`LockColumn`](crate::LockColumn):
//!   1. Own-row guards (`RowReadGuard` / `RowWriteGuard`) with `downgrade()`.
//!   2. Container-owned guards (runtime verification that row's recorded owner
//!      equals the locked container).
//!   3. Either-or-both guards (`DualGuardedColumn`: readable under either lock,
//!      writable only when holding both locks exclusively).

use core::cell::RefCell;
use core::fmt;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};

use rvisor_kernel_core::{LockLevel, ObjectKind};

use crate::handle::Handle;
use crate::plain::CachePadded;
use crate::quiescence::SnapshotEpochPin;

pub(crate) mod sealed_lock {
    pub trait Sealed {}
}

/// Unique identifier for a lock domain (a specific `LockColumn`, `ShardedLock`,
/// or `GlobalLock` instance), preventing a guard from one lock from unlocking a
/// column governed by another lock.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct LockDomainId(u64);

static NEXT_LOCK_DOMAIN_ID: AtomicU64 = AtomicU64::new(1);

impl LockDomainId {
    /// Allocate a fresh globally unique lock domain identifier.
    #[inline]
    pub fn next() -> Self {
        Self(NEXT_LOCK_DOMAIN_ID.fetch_add(1, Ordering::Relaxed))
    }

    /// Raw numeric identifier.
    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Error returned when acquiring a lock would violate [`LockLevel`] ordering.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockOrderError {
    pub requested_level: LockLevel,
    pub requested_key: u32,
    pub held_level: LockLevel,
    pub held_key: u32,
    pub reason: &'static str,
}

impl fmt::Display for LockOrderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "lock-order violation ({}): cannot acquire {:?}[{}] while holding {:?}[{}]",
            self.reason, self.requested_level, self.requested_key, self.held_level, self.held_key,
        )
    }
}

impl std::error::Error for LockOrderError {}

/// Error returned when a container-owned guard accesses a row whose recorded
/// owner does not match the locked container.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct OwnerMismatchError<C: ObjectKind> {
    pub locked_container: Handle<C>,
    pub recorded_owner: Handle<C>,
}

impl<C: ObjectKind> fmt::Display for OwnerMismatchError<C> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "container owner mismatch: locked {:?}, but row owner is {:?}",
            self.locked_container, self.recorded_owner
        )
    }
}

impl<C: ObjectKind> std::error::Error for OwnerMismatchError<C> {}

/// Error returned when a guard does not match the lock domain protecting a
/// column.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct LockDomainMismatchError {
    pub guard_domain: LockDomainId,
    pub expected_domain: LockDomainId,
}

impl fmt::Display for LockDomainMismatchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "lock domain mismatch: guard belongs to {:?}, column requires {:?}",
            self.guard_domain, self.expected_domain
        )
    }
}

impl std::error::Error for LockDomainMismatchError {}

// ---------------------------------------------------------------------------
// Per-thread LockLevel order tracker
// ---------------------------------------------------------------------------

const MAX_HELD_LOCKS: usize = 16;

#[derive(Copy, Clone, Debug)]
struct HeldEntry {
    level: LockLevel,
    domain: LockDomainId,
    key: u32,
    token_id: u64,
}

struct ThreadLockTracker {
    entries: [Option<HeldEntry>; MAX_HELD_LOCKS],
    len: usize,
    next_token: u64,
    enabled: bool,
}

impl ThreadLockTracker {
    const fn new() -> Self {
        Self {
            entries: [None; MAX_HELD_LOCKS],
            len: 0,
            next_token: 1,
            enabled: true,
        }
    }

    fn max_held(&self) -> Option<HeldEntry> {
        let mut best: Option<HeldEntry> = None;
        for entry in self.entries[..self.len].iter().flatten() {
            match best {
                None => best = Some(*entry),
                Some(b) => {
                    if (entry.level as u16) > (b.level as u16)
                        || (entry.level == b.level && entry.key > b.key)
                    {
                        best = Some(*entry);
                    }
                }
            }
        }
        best
    }

    fn holds_level(&self, level: LockLevel) -> bool {
        self.entries[..self.len]
            .iter()
            .flatten()
            .any(|e| e.level == level)
    }

    fn holds_exact(&self, level: LockLevel, domain: LockDomainId, key: u32) -> bool {
        self.entries[..self.len]
            .iter()
            .flatten()
            .any(|e| e.level == level && e.domain == domain && e.key == key)
    }

    #[inline]
    fn push(
        &mut self,
        level: LockLevel,
        domain: LockDomainId,
        key: u32,
        policy: LockAcquirePolicy,
    ) -> Result<u64, LockOrderError> {
        if !self.enabled {
            return Ok(0);
        }
        if self.len > 0
            && let Some(max) = self.max_held()
            && !level.may_acquire_after(max.level)
        {
            match policy {
                LockAcquirePolicy::StrictAscending => {
                    return Err(LockOrderError {
                        requested_level: level,
                        requested_key: key,
                        held_level: max.level,
                        held_key: max.key,
                        reason: "must acquire strictly ascending LockLevel",
                    });
                }
                LockAcquirePolicy::SameLevelAscendingIndex => {
                    if level != max.level || domain != max.domain || key <= max.key {
                        return Err(LockOrderError {
                            requested_level: level,
                            requested_key: key,
                            held_level: max.level,
                            held_key: max.key,
                            reason: "same-level pair must be acquired in strictly ascending index order",
                        });
                    }
                    if level == LockLevel::DentryRow && !self.holds_level(LockLevel::FsRename) {
                        return Err(LockOrderError {
                            requested_level: level,
                            requested_key: key,
                            held_level: max.level,
                            held_key: max.key,
                            reason: "unrelated DentryRow pairs require holding LockLevel::FsRename",
                        });
                    }
                }
                LockAcquirePolicy::TreeChild { parent_key } => {
                    if level != LockLevel::DentryRow
                        || level != max.level
                        || !self.holds_exact(LockLevel::DentryRow, domain, parent_key)
                        || key == parent_key
                    {
                        return Err(LockOrderError {
                            requested_level: level,
                            requested_key: key,
                            held_level: max.level,
                            held_key: max.key,
                            reason: "tree child lock requires holding parent DentryRow with no higher lock held",
                        });
                    }
                }
            }
        }

        assert!(
            self.len < MAX_HELD_LOCKS,
            "exceeded MAX_HELD_LOCKS ({MAX_HELD_LOCKS}) simultaneously held on one thread"
        );
        let token_id = self.next_token;
        self.next_token = self.next_token.wrapping_add(1).max(1);
        self.entries[self.len] = Some(HeldEntry {
            level,
            domain,
            key,
            token_id,
        });
        self.len += 1;
        Ok(token_id)
    }

    #[inline]
    fn remove(&mut self, token_id: u64) {
        if token_id == 0 {
            return;
        }
        // Fast path: LIFO release of the top entry (handles >99% of drops in O(1)).
        if self.len > 0
            && let Some(top) = self.entries[self.len - 1]
            && top.token_id == token_id
        {
            self.len -= 1;
            self.entries[self.len] = None;
            return;
        }
        // Out-of-order release (e.g., dropping outer lock while keeping inner lock).
        for i in (0..self.len).rev() {
            if let Some(entry) = self.entries[i]
                && entry.token_id == token_id
            {
                let last = self.len - 1;
                if i != last {
                    self.entries.copy_within(i + 1..self.len, i);
                }
                self.entries[last] = None;
                self.len -= 1;
                return;
            }
        }
        debug_assert!(
            false,
            "attempted to release untracked lock token {token_id}"
        );
    }
}

thread_local! {
    static LOCK_TRACKER: RefCell<ThreadLockTracker> = const { RefCell::new(ThreadLockTracker::new()) };
}

/// Policy controlling same-level acquisitions.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(crate) enum LockAcquirePolicy {
    /// Strictly ascending `LockLevel` (`new > max_held`).
    StrictAscending,
    /// Same-level acquisition permitted if `new_key > max_held_key` on the same
    /// lock domain (and for `DentryRow`, while holding `LockLevel::FsRename`).
    SameLevelAscendingIndex,
    /// Tree-shaped `DentryRow` parent-before-child acquisition.
    TreeChild { parent_key: u32 },
}

/// RAII token representing one held lock entry in the current thread's
/// lock-order tracker.
pub(crate) struct HeldLockToken {
    token_id: u64,
}

impl HeldLockToken {
    #[inline]
    pub(crate) fn acquire(
        level: LockLevel,
        domain: LockDomainId,
        key: u32,
        policy: LockAcquirePolicy,
    ) -> Result<Self, LockOrderError> {
        let token_id = LOCK_TRACKER.with(|t| t.borrow_mut().push(level, domain, key, policy))?;
        Ok(Self { token_id })
    }
}

impl Drop for HeldLockToken {
    #[inline]
    fn drop(&mut self) {
        let id = self.token_id;
        self.token_id = 0;
        if id != 0 {
            LOCK_TRACKER.with(|t| t.borrow_mut().remove(id));
        }
    }
}

/// Number of kernel locks currently held by the calling thread.
///
/// Used by [`DeferredList::drain`](crate::DeferredList::drain) and safe-point
/// assertions to verify that no guard is held.
#[inline]
pub fn held_lock_count() -> usize {
    LOCK_TRACKER.with(|t| t.borrow().len)
}

/// Highest [`LockLevel`] currently held by the calling thread, if any.
#[inline]
pub fn max_held_lock_level() -> Option<LockLevel> {
    LOCK_TRACKER.with(|t| t.borrow().max_held().map(|e| e.level))
}

/// Returns `true` if the calling thread currently holds any lock at `level`.
#[inline]
pub fn is_holding_lock_level(level: LockLevel) -> bool {
    LOCK_TRACKER.with(|t| t.borrow().holds_level(level))
}

/// Enable or disable runtime lock-order verification on the calling thread
/// (enabled by default). Returns the previous setting.
pub fn set_thread_lock_order_checking(enabled: bool) -> bool {
    LOCK_TRACKER.with(|t| {
        let mut tracker = t.borrow_mut();
        let prev = tracker.enabled;
        tracker.enabled = enabled;
        prev
    })
}

// ---------------------------------------------------------------------------
// Portable 4-byte RowLock with atomic downgrade() and zero OS syscalls
// ---------------------------------------------------------------------------

const WRITER_BIT: u32 = 1 << 31;
const WRITER_WAITING_BIT: u32 = 1 << 30;
const WAITERS_BIT: u32 = 1 << 29;
const READER_MASK: u32 = 0x1FFF_FFFF;

const WAIT_BUCKETS: usize = 256;

struct WaitBucket {
    mutex: Mutex<()>,
    cvar: Condvar,
}

fn wait_bucket_for(lock: &RowLock) -> &'static WaitBucket {
    static TABLE: OnceLock<Box<[CachePadded<WaitBucket>]>> = OnceLock::new();
    let buckets = TABLE.get_or_init(|| {
        let mut v = Vec::with_capacity(WAIT_BUCKETS);
        for _ in 0..WAIT_BUCKETS {
            v.push(CachePadded::new(WaitBucket {
                mutex: Mutex::new(()),
                cvar: Condvar::new(),
            }));
        }
        v.into_boxed_slice()
    });
    let addr = (lock as *const RowLock) as usize;
    let hash = (addr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15usize);
    &buckets[hash & (WAIT_BUCKETS - 1)]
}

/// Compact 4-byte reader-writer lock supporting shared read, exclusive write,
/// and atomic exclusive-to-shared `downgrade()`.
///
/// Lock columns are never serialized in snapshots; a freshly zeroed `RowLock`
/// starts unlocked.
#[repr(C)]
#[derive(Debug, Default)]
pub struct RowLock {
    state: AtomicU32,
}

const _: () = {
    assert!(core::mem::size_of::<RowLock>() == 4);
    assert!(core::mem::align_of::<RowLock>() == 4);
};

impl RowLock {
    /// Construct an unlocked `RowLock`.
    #[inline]
    pub const fn new() -> Self {
        Self {
            state: AtomicU32::new(0),
        }
    }

    /// Reset to unlocked state (only valid when no thread holds or contends on
    /// this lock, e.g. fresh chunk or post-quiescence slot reinitialization).
    #[inline]
    pub(crate) fn reset_unlocked(&self) {
        self.state.store(0, Ordering::Relaxed);
    }

    /// Attempt to acquire a shared read lock without blocking.
    #[inline]
    pub(crate) fn try_read_raw(&self) -> bool {
        let mut s = self.state.load(Ordering::Relaxed);
        loop {
            if (s & (WRITER_BIT | WRITER_WAITING_BIT)) != 0 {
                return false;
            }
            let readers = s & READER_MASK;
            debug_assert!(readers < READER_MASK, "RowLock reader count overflow");
            match self
                .state
                .compare_exchange_weak(s, s + 1, Ordering::Acquire, Ordering::Relaxed)
            {
                Ok(_) => return true,
                Err(actual) => s = actual,
            }
        }
    }

    /// Acquire a shared read lock, spinning briefly before parking on a sharded
    /// condition variable.
    #[inline]
    pub(crate) fn read_raw(&self) {
        if self.try_read_raw() {
            return;
        }
        self.read_slow();
    }

    #[cold]
    fn read_slow(&self) {
        let mut spins = 0u32;
        loop {
            if self.try_read_raw() {
                return;
            }
            if spins < 32 {
                spins += 1;
                core::hint::spin_loop();
                continue;
            }
            let bucket = wait_bucket_for(self);
            let guard = bucket.mutex.lock().unwrap();
            let mut s = self.state.load(Ordering::Acquire);
            let mut should_wait = false;
            loop {
                if (s & (WRITER_BIT | WRITER_WAITING_BIT)) == 0 {
                    // Lock is readable right now — retry without sleeping.
                    break;
                }
                if (s & WAITERS_BIT) != 0 {
                    should_wait = true;
                    break;
                }
                match self.state.compare_exchange_weak(
                    s,
                    s | WAITERS_BIT,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        should_wait = true;
                        break;
                    }
                    Err(actual) => s = actual,
                }
            }
            if should_wait {
                let _guard = bucket.cvar.wait(guard).unwrap();
            }
            spins = 0;
        }
    }

    /// Attempt to acquire an exclusive write lock without blocking.
    #[inline]
    pub(crate) fn try_write_raw(&self) -> bool {
        self.state
            .compare_exchange(0, WRITER_BIT, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Acquire an exclusive write lock, spinning briefly before parking.
    #[inline]
    pub(crate) fn write_raw(&self) {
        if self.try_write_raw() {
            return;
        }
        self.write_slow();
    }

    #[cold]
    fn write_slow(&self) {
        let mut spins = 0u32;
        loop {
            // Fast check: can claim exclusive lock if no readers and no writer,
            // even if WRITER_WAITING_BIT or WAITERS_BIT was left set by us.
            let mut s = self.state.load(Ordering::Relaxed);
            while (s & (WRITER_BIT | READER_MASK)) == 0 {
                // Preserve WAITERS_BIT in case other waiters are still queued.
                let next = WRITER_BIT | (s & WAITERS_BIT);
                match self.state.compare_exchange_weak(
                    s,
                    next,
                    Ordering::Acquire,
                    Ordering::Relaxed,
                ) {
                    Ok(_) => return,
                    Err(actual) => s = actual,
                }
            }

            if spins < 32 {
                spins += 1;
                core::hint::spin_loop();
                continue;
            }

            let bucket = wait_bucket_for(self);
            let guard = bucket.mutex.lock().unwrap();
            let mut s = self.state.load(Ordering::Acquire);
            let mut should_wait = false;
            loop {
                if (s & (WRITER_BIT | READER_MASK)) == 0 {
                    // Available now; retry without sleeping.
                    break;
                }
                let desired = s | WAITERS_BIT | WRITER_WAITING_BIT;
                if s == desired {
                    should_wait = true;
                    break;
                }
                match self.state.compare_exchange_weak(
                    s,
                    desired,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {
                        should_wait = true;
                        break;
                    }
                    Err(actual) => s = actual,
                }
            }
            if should_wait {
                let _guard = bucket.cvar.wait(guard).unwrap();
            }
            spins = 0;
        }
    }

    /// Release a shared read lock.
    #[inline]
    pub(crate) fn unlock_read_raw(&self) {
        let prev = self.state.fetch_sub(1, Ordering::Release);
        debug_assert!((prev & READER_MASK) > 0, "RowLock::unlock_read underflow");
        if (prev & READER_MASK) == 1 && (prev & WAITERS_BIT) != 0 {
            self.wake_all();
        }
    }

    /// Release an exclusive write lock.
    #[inline]
    pub(crate) fn unlock_write_raw(&self) {
        let prev = self.state.swap(0, Ordering::Release);
        debug_assert!(
            (prev & WRITER_BIT) != 0,
            "RowLock::unlock_write without writer"
        );
        if (prev & WAITERS_BIT) != 0 {
            self.wake_all();
        }
    }

    /// Atomically downgrade a held exclusive write lock to a shared read lock
    /// (1 reader), waking any waiting readers without ever dropping ownership.
    #[inline]
    pub(crate) fn downgrade_raw(&self) {
        let prev = self.state.swap(1, Ordering::Release);
        debug_assert!(
            (prev & WRITER_BIT) != 0 && (prev & READER_MASK) == 0,
            "RowLock::downgrade_raw without exclusive lock"
        );
        if (prev & WAITERS_BIT) != 0 {
            self.wake_all();
        }
    }

    #[cold]
    fn wake_all(&self) {
        let bucket = wait_bucket_for(self);
        let _guard = bucket.mutex.lock().unwrap_or_else(|e| e.into_inner());
        bucket.cvar.notify_all();
    }

    #[inline]
    pub(crate) fn try_read_guard(&self) -> Option<SnapshotRowReadGuard<'_>> {
        if self.try_read_raw() {
            Some(SnapshotRowReadGuard { lock: self })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn try_write_guard(&self) -> Option<SnapshotRowWriteGuard<'_>> {
        if self.try_write_raw() {
            Some(SnapshotRowWriteGuard { lock: self })
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn read_leaf_guard(&self) -> LeafReadGuard<'_> {
        self.read_raw();
        LeafReadGuard { lock: self }
    }
}

/// RAII guard for a non-blocking shared read lock acquired during a snapshot
/// read pass. Releases the underlying [`RowLock`] automatically on drop.
pub(crate) struct SnapshotRowReadGuard<'a> {
    lock: &'a RowLock,
}

impl Drop for SnapshotRowReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.unlock_read_raw();
    }
}

/// RAII guard for a non-blocking exclusive lock on an internal leaf lock.
pub(crate) struct SnapshotRowWriteGuard<'a> {
    lock: &'a RowLock,
}

impl Drop for SnapshotRowWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.unlock_write_raw();
    }
}

/// RAII guard for a blocking shared read lock on an internal leaf lock.
pub(crate) struct LeafReadGuard<'a> {
    lock: &'a RowLock,
}

impl Drop for LeafReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.unlock_read_raw();
    }
}

/// Fixed-size sharded leaf lock array used internally by `OwnerColumn` and
/// `OwnershipColumn` to synchronize rare attach/bind transitions against
/// concurrent snapshot reads without touching persisted `MAP_PRIVATE` pages.
pub(crate) struct ShardedLeafLocks {
    shards: Box<[CachePadded<RowLock>]>,
}

const LEAF_LOCK_SHARDS: usize = 64;

impl ShardedLeafLocks {
    pub(crate) fn new() -> Self {
        let mut shards = Vec::with_capacity(LEAF_LOCK_SHARDS);
        for _ in 0..LEAF_LOCK_SHARDS {
            shards.push(CachePadded::new(RowLock::new()));
        }
        Self {
            shards: shards.into_boxed_slice(),
        }
    }

    #[inline]
    fn shard_for(row_index: u32) -> usize {
        let h = row_index.wrapping_mul(0x9E37_79B1);
        ((h >> 16) as usize ^ (h as usize)) & (LEAF_LOCK_SHARDS - 1)
    }

    #[inline]
    pub(crate) fn read_shard(&self, row_index: u32) -> LeafReadGuard<'_> {
        self.shards[Self::shard_for(row_index)].read_leaf_guard()
    }

    #[inline]
    pub(crate) fn try_write_shard(&self, row_index: u32) -> Option<SnapshotRowWriteGuard<'_>> {
        self.shards[Self::shard_for(row_index)].try_write_guard()
    }
}

/// Outcome of a non-blocking shared read-lock attempt on a lock domain during
/// a snapshot read pass.
pub(crate) enum SnapshotLockAttempt<'a> {
    /// Acquired a shared read lock covering the target row.
    Locked(SnapshotRowReadGuard<'a>),
    /// No lock slot exists for the target row (backing lock chunk absent), so
    /// no exclusive write guard can exist for this row.
    NoSlot,
    /// The lock covering the target row is currently write-locked (or has a
    /// waiting writer).
    Busy,
}

/// Internal trait implemented by all lock-domain owners (`GlobalLock`,
/// `ShardedLock`, and `LockColumn`) so snapshot readers (`dump_full`,
/// `dump_dirty_delta*`, `dirty_pages_for_snapshot`) can acquire non-blocking
/// shared read locks without aliasing concurrent `&mut T` writers.
pub(crate) trait LockDomainAccess: Send + Sync {
    /// Pin the owning table's quiescence domain (for `LockColumn`s) so lock
    /// chunks cannot be unmapped while a [`SnapshotRowReadGuard`] borrows a
    /// `RowLock` inside them.
    fn pin_quiescence(&self) -> Option<SnapshotEpochPin<'_>> {
        None
    }

    /// For a table-wide [`GlobalLock`], attempt a single non-blocking shared
    /// read lock covering all rows. Returns `None` for sharded/per-row locks.
    fn try_read_global(&self) -> Option<Result<SnapshotRowReadGuard<'_>, ()>> {
        None
    }

    /// Attempt a non-blocking shared read lock covering `row_index`.
    fn try_read_row(&self, row_index: u32) -> SnapshotLockAttempt<'_>;
}

fn lock_domain_registry() -> &'static RwLock<HashMap<LockDomainId, Weak<dyn LockDomainAccess>>> {
    static REG: OnceLock<RwLock<HashMap<LockDomainId, Weak<dyn LockDomainAccess>>>> =
        OnceLock::new();
    REG.get_or_init(|| RwLock::new(HashMap::new()))
}

pub(crate) fn register_lock_domain(domain: LockDomainId, access: Weak<dyn LockDomainAccess>) {
    let mut map = lock_domain_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    map.insert(domain, access);
}

pub(crate) fn unregister_lock_domain(domain: LockDomainId) {
    let mut map = lock_domain_registry()
        .write()
        .unwrap_or_else(|e| e.into_inner());
    map.remove(&domain);
}

pub(crate) fn resolve_lock_domain(domain: LockDomainId) -> Option<Arc<dyn LockDomainAccess>> {
    let map = lock_domain_registry()
        .read()
        .unwrap_or_else(|e| e.into_inner());
    map.get(&domain).and_then(Weak::upgrade)
}

// ---------------------------------------------------------------------------
// Lock guard traits (used by GuardedColumn, ContainerGuardedColumn, DualGuardedColumn)
// ---------------------------------------------------------------------------

/// Sealed capability proving a shared (or exclusive) lock is currently held.
pub trait ReadLockToken: sealed_lock::Sealed {
    /// Lock domain this guard belongs to.
    fn lock_domain(&self) -> LockDomainId;

    /// `LockLevel` of this guard.
    fn lock_level(&self) -> LockLevel;

    /// If this is a per-row lock, returns `Some(row_index)`; returns `None` for
    /// table-wide (`GlobalLock`) locks.
    fn locked_row_index(&self) -> Option<u32>;

    /// If this is a sharded lock, returns `Some(shard_index)`; otherwise `None`.
    fn locked_shard(&self) -> Option<(usize, usize)> {
        None
    }
}

/// Sealed capability proving an **exclusive** write lock is currently held.
pub trait WriteLockToken: ReadLockToken {}

// ---------------------------------------------------------------------------
// GlobalLock (table-wide lock, e.g. ProcessTree, FsRename)
// ---------------------------------------------------------------------------

struct GlobalLockInner {
    domain: LockDomainId,
    lock: CachePadded<RowLock>,
}

impl LockDomainAccess for GlobalLockInner {
    #[inline]
    fn try_read_global(&self) -> Option<Result<SnapshotRowReadGuard<'_>, ()>> {
        Some(self.lock.try_read_guard().ok_or(()))
    }

    #[inline]
    fn try_read_row(&self, _row_index: u32) -> SnapshotLockAttempt<'_> {
        match self.lock.try_read_guard() {
            Some(g) => SnapshotLockAttempt::Locked(g),
            None => SnapshotLockAttempt::Busy,
        }
    }
}

impl Drop for GlobalLockInner {
    fn drop(&mut self) {
        unregister_lock_domain(self.domain);
    }
}

/// Table-wide reader-writer lock sitting at a single [`LockLevel`].
pub struct GlobalLock {
    level: LockLevel,
    domain: LockDomainId,
    inner: Arc<GlobalLockInner>,
}

impl GlobalLock {
    /// Create a new table-wide lock at `level`.
    pub fn new(level: LockLevel) -> Self {
        let domain = LockDomainId::next();
        let inner = Arc::new(GlobalLockInner {
            domain,
            lock: CachePadded::new(RowLock::new()),
        });
        let weak: Weak<dyn LockDomainAccess> = Arc::downgrade(&inner) as Weak<dyn LockDomainAccess>;
        register_lock_domain(domain, weak);
        Self {
            level,
            domain,
            inner,
        }
    }

    #[inline]
    pub fn level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    pub fn domain(&self) -> LockDomainId {
        self.domain
    }

    /// Acquire shared read access, enforcing [`LockLevel`] ordering (panics on
    /// lock-order violation).
    pub fn read(&self) -> GlobalReadGuard<'_> {
        self.try_read_checked().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire shared read access, returning `Err(LockOrderError)` on lock-order
    /// violation instead of panicking.
    pub fn try_read_checked(&self) -> Result<GlobalReadGuard<'_>, LockOrderError> {
        let token = HeldLockToken::acquire(
            self.level,
            self.domain,
            0,
            LockAcquirePolicy::StrictAscending,
        )?;
        self.inner.lock.read_raw();
        Ok(GlobalReadGuard {
            lock: self,
            _token: token,
        })
    }

    /// Acquire exclusive write access, enforcing [`LockLevel`] ordering (panics
    /// on lock-order violation).
    pub fn write(&self) -> GlobalWriteGuard<'_> {
        self.try_write_checked().unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire exclusive write access, returning `Err(LockOrderError)` on
    /// lock-order violation instead of panicking.
    pub fn try_write_checked(&self) -> Result<GlobalWriteGuard<'_>, LockOrderError> {
        let token = HeldLockToken::acquire(
            self.level,
            self.domain,
            0,
            LockAcquirePolicy::StrictAscending,
        )?;
        self.inner.lock.write_raw();
        Ok(GlobalWriteGuard {
            lock: self,
            token: Some(token),
        })
    }
}

/// Shared guard for a [`GlobalLock`].
pub struct GlobalReadGuard<'a> {
    lock: &'a GlobalLock,
    _token: HeldLockToken,
}

impl sealed_lock::Sealed for GlobalReadGuard<'_> {}

impl ReadLockToken for GlobalReadGuard<'_> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.lock.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.lock.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        None
    }
}

impl fmt::Debug for GlobalReadGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalReadGuard")
            .field("level", &self.lock.level)
            .finish()
    }
}

impl Drop for GlobalReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.inner.lock.unlock_read_raw();
    }
}

/// Exclusive guard for a [`GlobalLock`]. Supports atomic [`Self::downgrade`].
pub struct GlobalWriteGuard<'a> {
    lock: &'a GlobalLock,
    token: Option<HeldLockToken>,
}

impl<'a> GlobalWriteGuard<'a> {
    /// Atomically downgrade this exclusive lock to a shared [`GlobalReadGuard`]
    /// without releasing ownership.
    #[inline]
    pub fn downgrade(mut self) -> GlobalReadGuard<'a> {
        let lock = self.lock;
        let token = self
            .token
            .take()
            .expect("GlobalWriteGuard already consumed");
        lock.inner.lock.downgrade_raw();
        core::mem::forget(self);
        GlobalReadGuard {
            lock,
            _token: token,
        }
    }
}

impl sealed_lock::Sealed for GlobalWriteGuard<'_> {}

impl ReadLockToken for GlobalWriteGuard<'_> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.lock.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.lock.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        None
    }
}

impl WriteLockToken for GlobalWriteGuard<'_> {}

impl fmt::Debug for GlobalWriteGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GlobalWriteGuard")
            .field("level", &self.lock.level)
            .finish()
    }
}

impl Drop for GlobalWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.lock.inner.lock.unlock_write_raw();
        // `self.token` drops immediately after releasing the lock.
    }
}

// ---------------------------------------------------------------------------
// ShardedLock (hash-sharded lock table, e.g. FutexBucket or hash buckets)
// ---------------------------------------------------------------------------

struct ShardedLockInner {
    domain: LockDomainId,
    mask: usize,
    shards: Box<[CachePadded<RowLock>]>,
}

impl ShardedLockInner {
    #[inline]
    fn shard_for(&self, key: u32) -> usize {
        let h = key.wrapping_mul(0x9E37_79B1);
        ((h >> 16) as usize ^ (h as usize)) & self.mask
    }
}

impl LockDomainAccess for ShardedLockInner {
    #[inline]
    fn try_read_row(&self, row_index: u32) -> SnapshotLockAttempt<'_> {
        let shard = self.shard_for(row_index);
        match self.shards[shard].try_read_guard() {
            Some(g) => SnapshotLockAttempt::Locked(g),
            None => SnapshotLockAttempt::Busy,
        }
    }
}

impl Drop for ShardedLockInner {
    fn drop(&mut self) {
        unregister_lock_domain(self.domain);
    }
}

/// Sharded reader-writer lock array at a single [`LockLevel`], with each shard
/// padded to 64 bytes to prevent false sharing.
pub struct ShardedLock {
    level: LockLevel,
    domain: LockDomainId,
    inner: Arc<ShardedLockInner>,
}

impl ShardedLock {
    /// Create a sharded lock with `shard_count` shards (must be a non-zero
    /// power of two).
    pub fn new(level: LockLevel, shard_count: usize) -> Self {
        assert!(
            shard_count.is_power_of_two(),
            "ShardedLock shard_count must be a non-zero power of two"
        );
        let mut shards = Vec::with_capacity(shard_count);
        for _ in 0..shard_count {
            shards.push(CachePadded::new(RowLock::new()));
        }
        let domain = LockDomainId::next();
        let inner = Arc::new(ShardedLockInner {
            domain,
            mask: shard_count - 1,
            shards: shards.into_boxed_slice(),
        });
        let weak: Weak<dyn LockDomainAccess> = Arc::downgrade(&inner) as Weak<dyn LockDomainAccess>;
        register_lock_domain(domain, weak);
        Self {
            level,
            domain,
            inner,
        }
    }

    #[inline]
    pub fn level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    pub fn domain(&self) -> LockDomainId {
        self.domain
    }

    #[inline]
    pub fn shard_count(&self) -> usize {
        self.inner.shards.len()
    }

    /// Map a row index (or bucket key) to its shard index.
    #[inline]
    pub fn shard_for(&self, key: u32) -> usize {
        self.inner.shard_for(key)
    }

    /// Acquire shared read access to the shard covering `key`.
    pub fn read(&self, key: u32) -> ShardedReadGuard<'_> {
        let shard = self.shard_for(key);
        self.try_read_shard_checked(shard)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire shared read access to an explicit shard index, returning
    /// `Err(LockOrderError)` on violation.
    pub fn try_read_shard_checked(
        &self,
        shard: usize,
    ) -> Result<ShardedReadGuard<'_>, LockOrderError> {
        assert!(shard < self.inner.shards.len());
        let token = HeldLockToken::acquire(
            self.level,
            self.domain,
            shard as u32,
            LockAcquirePolicy::StrictAscending,
        )?;
        self.inner.shards[shard].read_raw();
        Ok(ShardedReadGuard {
            parent: self,
            shard,
            _token: token,
        })
    }

    /// Acquire exclusive write access to the shard covering `key`.
    pub fn write(&self, key: u32) -> ShardedWriteGuard<'_> {
        let shard = self.shard_for(key);
        self.try_write_shard_checked(shard)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire exclusive write access to an explicit shard index, returning
    /// `Err(LockOrderError)` on violation.
    pub fn try_write_shard_checked(
        &self,
        shard: usize,
    ) -> Result<ShardedWriteGuard<'_>, LockOrderError> {
        assert!(shard < self.inner.shards.len());
        let token = HeldLockToken::acquire(
            self.level,
            self.domain,
            shard as u32,
            LockAcquirePolicy::StrictAscending,
        )?;
        self.inner.shards[shard].write_raw();
        Ok(ShardedWriteGuard {
            parent: self,
            shard,
            token: Some(token),
        })
    }

    /// Acquire two distinct shards in strictly ascending shard order (e.g., for
    /// futex requeue across two buckets).
    pub fn write_pair(
        &self,
        shard_a: usize,
        shard_b: usize,
    ) -> (ShardedWriteGuard<'_>, Option<ShardedWriteGuard<'_>>) {
        assert!(shard_a < self.inner.shards.len() && shard_b < self.inner.shards.len());
        if shard_a == shard_b {
            return (
                self.try_write_shard_checked(shard_a)
                    .unwrap_or_else(|e| panic!("{e}")),
                None,
            );
        }
        let (lo, hi) = if shard_a < shard_b {
            (shard_a, shard_b)
        } else {
            (shard_b, shard_a)
        };
        let g_lo = self
            .try_write_shard_checked(lo)
            .unwrap_or_else(|e| panic!("{e}"));
        let token_hi = HeldLockToken::acquire(
            self.level,
            self.domain,
            hi as u32,
            LockAcquirePolicy::SameLevelAscendingIndex,
        )
        .unwrap_or_else(|e| panic!("{e}"));
        self.inner.shards[hi].write_raw();
        let g_hi = ShardedWriteGuard {
            parent: self,
            shard: hi,
            token: Some(token_hi),
        };
        (g_lo, Some(g_hi))
    }
}

/// Shared guard for one shard of a [`ShardedLock`].
pub struct ShardedReadGuard<'a> {
    parent: &'a ShardedLock,
    shard: usize,
    _token: HeldLockToken,
}

impl ShardedReadGuard<'_> {
    #[inline]
    pub fn shard(&self) -> usize {
        self.shard
    }
}

impl sealed_lock::Sealed for ShardedReadGuard<'_> {}

impl ReadLockToken for ShardedReadGuard<'_> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.parent.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.parent.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        None
    }

    #[inline]
    fn locked_shard(&self) -> Option<(usize, usize)> {
        Some((self.shard, self.parent.inner.mask))
    }
}

impl fmt::Debug for ShardedReadGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShardedReadGuard")
            .field("level", &self.parent.level)
            .field("shard", &self.shard)
            .finish()
    }
}

impl Drop for ShardedReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.parent.inner.shards[self.shard].unlock_read_raw();
    }
}

/// Exclusive guard for one shard of a [`ShardedLock`]. Supports atomic
/// [`Self::downgrade`].
pub struct ShardedWriteGuard<'a> {
    parent: &'a ShardedLock,
    shard: usize,
    token: Option<HeldLockToken>,
}

impl<'a> ShardedWriteGuard<'a> {
    #[inline]
    pub fn shard(&self) -> usize {
        self.shard
    }

    /// Atomically downgrade this exclusive shard lock to a shared guard.
    #[inline]
    pub fn downgrade(mut self) -> ShardedReadGuard<'a> {
        let parent = self.parent;
        let shard = self.shard;
        let token = self
            .token
            .take()
            .expect("ShardedWriteGuard already consumed");
        parent.inner.shards[shard].downgrade_raw();
        core::mem::forget(self);
        ShardedReadGuard {
            parent,
            shard,
            _token: token,
        }
    }
}

impl sealed_lock::Sealed for ShardedWriteGuard<'_> {}

impl ReadLockToken for ShardedWriteGuard<'_> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.parent.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.parent.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        None
    }

    #[inline]
    fn locked_shard(&self) -> Option<(usize, usize)> {
        Some((self.shard, self.parent.inner.mask))
    }
}

impl WriteLockToken for ShardedWriteGuard<'_> {}

impl fmt::Debug for ShardedWriteGuard<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShardedWriteGuard")
            .field("level", &self.parent.level)
            .field("shard", &self.shard)
            .finish()
    }
}

impl Drop for ShardedWriteGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.parent.inner.shards[self.shard].unlock_write_raw();
    }
}
