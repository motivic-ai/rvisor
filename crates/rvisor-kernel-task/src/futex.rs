//! Sharded futex bucket table and robust futex list cleanup (Package F7).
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
//!   before calling [`TaskTables::wait_with_ticket`] (`WaitKind::Interruptible`).

use core::fmt;
use core::sync::atomic::{AtomicU32, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_core::{HostError, LockLevel, ObjectKind};
use rvisor_kernel_table::{
    AtomicColumn, ContainerGuardedColumn, GuardedColumn, Handle, ListHead, ListLinks, LockColumn,
    OwnerColumn, PrivateOwner, RegisteredThread, RowWriteGuard, Table, TableConfig, TableSet,
    define_plain, held_lock_count,
};

use crate::clock::Deadline;
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind};
use crate::tables::TaskTables;
use crate::wait::{WaitKind, WaitResult};

// ============================================================================
// Linux Futex & Robust List ABI Constants
// ============================================================================

pub const FUTEX_WAIT: u32 = 0;
pub const FUTEX_WAKE: u32 = 1;
pub const FUTEX_REQUEUE: u32 = 3;
pub const FUTEX_CMP_REQUEUE: u32 = 4;
pub const FUTEX_WAKE_OP: u32 = 5;
pub const FUTEX_LOCK_PI: u32 = 6;
pub const FUTEX_UNLOCK_PI: u32 = 7;
pub const FUTEX_TRYLOCK_PI: u32 = 8;
pub const FUTEX_WAIT_BITSET: u32 = 9;
pub const FUTEX_WAKE_BITSET: u32 = 10;

pub const FUTEX_PRIVATE_FLAG: u32 = 128;
pub const FUTEX_CLOCK_REALTIME: u32 = 256;
pub const FUTEX_CMD_MASK: u32 = !(FUTEX_PRIVATE_FLAG | FUTEX_CLOCK_REALTIME);

/// `FUTEX_WAKE_OP` atomic operation codes (bits 30..28 of `val3`).
pub const FUTEX_OP_SET: u32 = 0;
pub const FUTEX_OP_ADD: u32 = 1;
pub const FUTEX_OP_OR: u32 = 2;
pub const FUTEX_OP_ANDN: u32 = 3;
pub const FUTEX_OP_XOR: u32 = 4;
/// Bit 31 of `val3` (`op` bit 3): interpret `oparg` as `1 << (oparg & 31)`.
pub const FUTEX_OP_OPARG_SHIFT: u32 = 8;

/// `FUTEX_WAKE_OP` comparison codes (bits 27..24 of `val3`, signed `i32`).
pub const FUTEX_OP_CMP_EQ: u32 = 0;
pub const FUTEX_OP_CMP_NE: u32 = 1;
pub const FUTEX_OP_CMP_LT: u32 = 2;
pub const FUTEX_OP_CMP_LE: u32 = 3;
pub const FUTEX_OP_CMP_GT: u32 = 4;
pub const FUTEX_OP_CMP_GE: u32 = 5;

/// Encode `(op, oparg, cmp, cmparg)` into Linux's `FUTEX_WAKE_OP` `val3` word
/// (`FUTEX_OP(op, oparg, cmp, cmparg)` in `include/uapi/linux/futex.h`).
#[inline]
pub const fn futex_wake_op_val3(op: u32, oparg: i32, cmp: u32, cmparg: i32) -> u32 {
    ((op & 0xf) << 28)
        | ((cmp & 0xf) << 24)
        | (((oparg as u32) & 0xfff) << 12)
        | ((cmparg as u32) & 0xfff)
}

/// Default bitset matching all wake/wait bitsets (`FUTEX_BITSET_MATCH_ANY`).
pub const FUTEX_BITSET_MATCH_ANY: u32 = 0xffff_ffff;

/// `sizeof(struct robust_list_head)` on 64-bit Linux (3 × 8 bytes).
pub const ROBUST_LIST_HEAD_SIZE: u64 = 24;
/// Maximum robust list entries walked on thread exit (`ROBUST_LIST_LIMIT`).
pub const ROBUST_LIST_LIMIT: usize = 2048;

/// Bit set in guest futex word when waiters may be parked (`FUTEX_WAITERS`).
pub const FUTEX_WAITERS: u32 = 0x8000_0000;
/// Bit set in guest futex word by kernel when owning thread dies (`FUTEX_OWNER_DIED`).
pub const FUTEX_OWNER_DIED: u32 = 0x4000_0000;
/// Mask extracting the owning TID from a robust futex word (`FUTEX_TID_MASK`).
pub const FUTEX_TID_MASK: u32 = 0x3fff_ffff;

/// Default number of sharded futex hash buckets (power of two).
pub const DEFAULT_FUTEX_BUCKETS: usize = 256;

const KEY_KIND_PRIVATE: u32 = 0;
const KEY_KIND_SHARED: u32 = 1;
const KEY_KIND_SHARED_PRIVATE: u32 = 2;
const KEY_KIND_SHARED_ANON: u32 = 3;
const KEY_KIND_MASK: u32 = 0x7fff_ffff;
const KEY_FLAG_PI: u32 = 0x8000_0000;
/// Linux `EDEADLK` (35 on both arm64 and x86_64).
const ERRNO_EDEADLK: Errno = Errno(35);

// ============================================================================
// Internal Table Kinds & Plain Row Types
// ============================================================================

/// Internal table object kind for a sharded futex hash bucket.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct FutexBucketKind;

impl ObjectKind for FutexBucketKind {
    const KIND_ID: u16 = 0xFF03;
    const NAME: &'static str = "futex_bucket";
    const IS_COUNTED: bool = false;
}

/// Internal table object kind for an active futex waiter row.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct FutexWaiterKind;

impl ObjectKind for FutexWaiterKind {
    const KIND_ID: u16 = 0xFF04;
    const NAME: &'static str = "futex_waiter";
    const IS_COUNTED: bool = false;
}

define_plain! {
    /// Per-waiter state container-guarded by its owning [`FutexBucketKind`]
    /// (32 bytes, zero padding).
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct FutexWaiterState {
        key_kind: u32,
        bitset: u32,
        key_id: u64,
        key_addr: u64,
        task: Handle<Task>,
    }
}

const _: () = {
    assert!(core::mem::size_of::<FutexWaiterState>() == 32);
};

impl FutexWaiterState {
    #[inline]
    fn from_key(key: FutexKey, bitset: u32, task: Handle<Task>) -> Self {
        let (key_kind, key_id, key_addr) = key.encode();
        Self {
            key_kind,
            bitset,
            key_id,
            key_addr,
            task,
        }
    }

    #[inline]
    fn from_pi_key(key: FutexKey, waiter_tid: u32, task: Handle<Task>) -> Self {
        let (key_kind, key_id, key_addr) = key.encode();
        Self {
            key_kind: key_kind | KEY_FLAG_PI,
            bitset: waiter_tid & FUTEX_TID_MASK,
            key_id,
            key_addr,
            task,
        }
    }

    #[inline]
    const fn is_pi(&self) -> bool {
        (self.key_kind & KEY_FLAG_PI) != 0
    }

    #[inline]
    const fn pi_waiter_tid(&self) -> u32 {
        self.bitset & FUTEX_TID_MASK
    }

    #[inline]
    fn key(&self) -> FutexKey {
        match self.key_kind & KEY_KIND_MASK {
            KEY_KIND_PRIVATE => FutexKey::Private {
                address_space: Handle::from_u64(self.key_id),
                uaddr: self.key_addr,
            },
            KEY_KIND_SHARED_PRIVATE => FutexKey::SharedPrivate {
                address_space: Handle::from_u64(self.key_id),
                uaddr: self.key_addr,
            },
            KEY_KIND_SHARED_ANON => FutexKey::SharedAnon {
                extent_id: self.key_id,
                offset: self.key_addr,
            },
            _ => FutexKey::Shared {
                backing_id: self.key_id,
                offset: self.key_addr,
            },
        }
    }

    #[inline]
    fn matches_key(&self, key: FutexKey) -> bool {
        let (kind, id, addr) = key.encode();
        (self.key_kind & KEY_KIND_MASK) == kind && self.key_id == id && self.key_addr == addr
    }

    #[inline]
    fn set_key(&mut self, key: FutexKey) {
        let (kind, id, addr) = key.encode();
        self.key_kind = (self.key_kind & KEY_FLAG_PI) | kind;
        self.key_id = id;
        self.key_addr = addr;
    }
}

// ============================================================================
// Public Futex Key, Memory Trait, Error, and Robust List Types
// ============================================================================

/// Key identifying a futex wait queue entry across private or shared memory.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum FutexKey {
    /// Process-private futex (`FUTEX_PRIVATE_FLAG`), keyed by address space + aligned guest `uaddr`.
    Private {
        address_space: Handle<AddressSpace>,
        uaddr: u64,
    },
    /// Non-private futex (`!FUTEX_PRIVATE_FLAG`) on a `MAP_PRIVATE` mapping:
    /// scoped to `(address_space, uaddr)` (survives CoW, does not cross `fork()`),
    /// distinct from [`Self::Private`] so mismatched `FUTEX_PRIVATE_FLAG` never wakes.
    SharedPrivate {
        address_space: Handle<AddressSpace>,
        uaddr: u64,
    },
    /// Shared-memory / file-backed futex, keyed by stable backing identity + aligned byte offset.
    Shared { backing_id: u64, offset: u64 },
    /// Anonymous `MAP_SHARED` futex, keyed by materialized `ExtentId` + aligned byte offset.
    SharedAnon { extent_id: u64, offset: u64 },
}

impl FutexKey {
    /// Return the aligned address or byte offset component of this key.
    #[inline]
    pub const fn addr(self) -> u64 {
        match self {
            Self::Private { uaddr, .. } | Self::SharedPrivate { uaddr, .. } => uaddr,
            Self::Shared { offset, .. } | Self::SharedAnon { offset, .. } => offset,
        }
    }

    /// Return the identity component (`address_space.to_u64()`, `backing_id`, or `extent_id`).
    #[inline]
    pub const fn id(self) -> u64 {
        match self {
            Self::Private { address_space, .. } | Self::SharedPrivate { address_space, .. } => {
                address_space.to_u64()
            }
            Self::Shared { backing_id, .. } => backing_id,
            Self::SharedAnon { extent_id, .. } => extent_id,
        }
    }

    #[inline]
    const fn encode(self) -> (u32, u64, u64) {
        match self {
            Self::Private {
                address_space,
                uaddr,
            } => (KEY_KIND_PRIVATE, address_space.to_u64(), uaddr),
            Self::SharedPrivate {
                address_space,
                uaddr,
            } => (KEY_KIND_SHARED_PRIVATE, address_space.to_u64(), uaddr),
            Self::Shared { backing_id, offset } => (KEY_KIND_SHARED, backing_id, offset),
            Self::SharedAnon { extent_id, offset } => (KEY_KIND_SHARED_ANON, extent_id, offset),
        }
    }

    #[inline]
    const fn hash_u64(self) -> u64 {
        let (kind, id, addr) = self.encode();
        let mut h = id
            .wrapping_mul(0x9E37_79B9_7F4A_7C15)
            .wrapping_add(addr >> 2)
            ^ ((kind as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9));
        h ^= h >> 30;
        h = h.wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94D0_49BB_1331_11EB);
        h ^ (h >> 31)
    }
}

/// Errors returned by non-faulting resident guest futex memory accesses.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FutexMemError {
    /// Target page is not resident (or requires COW break). Caller MUST drop
    /// `LockLevel::FutexBucket` first, fault the page in outside all locks, and retry.
    WouldFault,
    /// Unmapped or inaccessible guest address (`EFAULT`).
    Fault,
    /// Guest address is not naturally aligned (`EINVAL`).
    Unaligned,
}

/// Non-faulting resident guest atomic-word seam used by [`FutexTable`] under
/// [`LockLevel::FutexBucket`] (`LockLevel::allows_nonfaulting_guest_access() == true`).
pub trait GuestFutexMemory {
    /// Atomically load a 32-bit futex word from resident guest memory without
    /// blocking or faulting.
    fn load_u32_nonfaulting(&self, uaddr: u64) -> Result<u32, FutexMemError>;

    /// Atomically compare-exchange a 32-bit futex word in resident guest memory
    /// without blocking or faulting.
    ///
    /// Returns `Ok(Ok(prev))` if `*uaddr == expected` and `desired` was stored,
    /// or `Ok(Err(actual))` if `*uaddr` held `actual != expected`.
    fn cmpxchg_u32_nonfaulting(
        &self,
        uaddr: u64,
        expected: u32,
        desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError>;

    /// Read a 64-bit little-endian word from guest memory (used when walking
    /// `struct robust_list_head` / `struct robust_list`).
    ///
    /// Default implementation composes two 32-bit loads (`uaddr` and `uaddr + 4`).
    fn load_u64_nonfaulting(&self, uaddr: u64) -> Result<u64, FutexMemError> {
        if (uaddr & 7) != 0 {
            return Err(FutexMemError::Unaligned);
        }
        let hi_addr = uaddr.checked_add(4).ok_or(FutexMemError::Fault)?;
        let lo = self.load_u32_nonfaulting(uaddr)? as u64;
        let hi = self.load_u32_nonfaulting(hi_addr)? as u64;
        Ok(lo | (hi << 32))
    }

    /// Called by `futex_wait*` after the waiter is queued and every lock is
    /// dropped, just before blocking. Returning `false` (the word's backing may
    /// have changed since it was resolved outside the bucket lock) unqueues the
    /// waiter and returns [`FutexError::WouldFault`] so the caller re-resolves
    /// and retries, closing the lost-wakeup window.
    fn still_current(&self) -> bool {
        true
    }
}

/// Error or retry outcome returned by [`FutexTable`] operations.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum FutexError {
    /// Standard Linux errno (`EAGAIN`, `EINVAL`, `EFAULT`, `ETIMEDOUT`, `EINTR`, `ENOMEM`).
    Errno(Errno),
    /// Guest page at `uaddr` was not resident under `LockLevel::FutexBucket`.
    /// The bucket lock has **already been dropped**; caller should fault in
    /// `uaddr` outside all locks and retry.
    WouldFault(u64),
    /// `futex_wait` was interrupted by a stop-the-world request. The task's
    /// `RestartRecord` preserves any armed deadline and the waiter's current
    /// (possibly requeued) key so it restarts transparently after resume.
    InterruptedForStop,
}

impl FutexError {
    /// Convert into a Linux [`Errno`] (mapping `InterruptedForStop` to `ERESTARTSYS`
    /// and `WouldFault` to `EAGAIN` if not handled by a fault-retry loop).
    #[inline]
    pub const fn to_errno(self) -> Errno {
        match self {
            Self::Errno(e) => e,
            Self::WouldFault(_) => Errno::EAGAIN,
            Self::InterruptedForStop => Errno::ERESTARTSYS,
        }
    }
}

impl fmt::Display for FutexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Errno(e) => write!(f, "futex failed: errno {}", e.raw()),
            Self::WouldFault(addr) => write!(f, "futex guest memory would fault at {addr:#x}"),
            Self::InterruptedForStop => write!(f, "futex wait interrupted for stop-the-world"),
        }
    }
}

impl std::error::Error for FutexError {}

/// Detailed counts returned by [`FutexTable::futex_requeue_detailed`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct FutexRequeueResult {
    /// Number of waiters woken from `key1`.
    pub woken: u32,
    /// Number of remaining waiters moved from `key1` to `key2`.
    pub requeued: u32,
}

impl FutexRequeueResult {
    /// Total `woken + requeued` (Linux `FUTEX_CMP_REQUEUE` return value).
    #[inline]
    pub const fn total(self) -> u32 {
        self.woken.saturating_add(self.requeued)
    }
}

/// Per-task robust futex list registration (`set_robust_list` / `get_robust_list`).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RobustListState {
    pub head: u64,
    pub len: u64,
}

impl RobustListState {
    /// Validate and construct a [`RobustListState`] (`len` must equal
    /// [`ROBUST_LIST_HEAD_SIZE`] = 24 on 64-bit Linux).
    #[inline]
    pub const fn new(head: u64, len: u64) -> Result<Self, Errno> {
        if len != ROBUST_LIST_HEAD_SIZE {
            return Err(Errno::EINVAL);
        }
        Ok(Self { head, len })
    }

    /// Returns `true` if a non-null robust list head is registered.
    #[inline]
    pub const fn is_active(self) -> bool {
        self.head != 0 && self.len == ROBUST_LIST_HEAD_SIZE
    }
}

/// Outcome of phase 1 of `FUTEX_LOCK_PI` (atomic check/CAS + optional PI waiter enqueue).
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum PiLockBegin {
    /// Lock was unowned and has been acquired atomically by the caller.
    Acquired,
    /// Lock is contended; `FUTEX_WAITERS` was set and the caller is queued as a PI waiter.
    Queued(Handle<FutexWaiterKind>),
}

#[derive(Copy, Clone)]
struct PiWaiterEntry {
    waiter: Handle<FutexWaiterKind>,
    tid: u32,
    task: Handle<Task>,
}

/// Summary of work performed by [`FutexTable::exit_robust_list`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RobustListExitReport {
    /// Number of list entries (including `list_op_pending`) inspected.
    pub entries_walked: usize,
    /// Number of futex words owned by the exiting TID marked with `FUTEX_OWNER_DIED`.
    pub futexes_marked_died: usize,
    /// Total waiting tasks woken across affected futexes.
    pub waiters_woken: u32,
}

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

    /// `FUTEX_WAIT`: wait on `key` while `*uaddr == expected_val`, matching any
    /// wake bitset ([`FUTEX_BITSET_MATCH_ANY`]).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        expected_val: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        self.futex_wait_bitset_at(
            tasks,
            owner,
            key,
            key.addr(),
            expected_val,
            FUTEX_BITSET_MATCH_ANY,
            deadline,
            mem,
            thread,
        )
    }

    /// `FUTEX_WAIT_BITSET`: wait on `key` (reading guest word at `key.addr()`)
    /// while `*uaddr == expected_val`, waking only for wakes whose bitset
    /// intersects `bitset`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait_bitset(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        expected_val: u32,
        bitset: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        self.futex_wait_bitset_at(
            tasks,
            owner,
            key,
            key.addr(),
            expected_val,
            bitset,
            deadline,
            mem,
            thread,
        )
    }

    /// `FUTEX_WAIT_BITSET` with an explicit guest `uaddr` (needed when `key` is
    /// [`FutexKey::Shared`] whose virtual `uaddr` differs from `offset`).
    ///
    /// # Non-Faulting Guarantee
    /// Checks `*uaddr == expected_val` strictly under `LockLevel::FutexBucket`.
    /// If `mem.load_u32_nonfaulting(uaddr)` returns [`FutexMemError::WouldFault`],
    /// drops `LockLevel::FutexBucket` **first** (`held_lock_count() == 0`) and
    /// returns `Err(FutexError::WouldFault(uaddr))`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wait_bitset_at(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        key: FutexKey,
        uaddr: u64,
        expected_val: u32,
        bitset: u32,
        deadline: Option<Deadline>,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        if bitset == 0 || (key.addr() & 3) != 0 || (uaddr & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let task = owner.handle();
        let bucket_idx = self.bucket_index(key);

        // Pre-allocate waiter draft outside ALL locks.
        let mut draft = self
            .waiters
            .alloc_draft(thread)
            .map_err(|_| FutexError::Errno(Errno::ENOMEM))?;
        self.waiter_state
            .init(&mut draft, FutexWaiterState::from_key(key, bitset, task));
        self.waiter_links.init(&mut draft, ListLinks::unlinked());
        self.waiter_woken
            .init(&draft, |w| w.store(0, Ordering::Relaxed));

        // Atomic check + enqueue under LockLevel::FutexBucket (140).
        let waiter_handle = {
            let mut guard = self.lock_bucket(bucket_idx);
            let actual = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    // MUST drop FutexBucket lock before returning WouldFault!
                    drop(guard);
                    drop(draft);
                    debug_assert_eq!(held_lock_count(), 0);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            if actual != expected_val {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(Errno::EAGAIN));
            }

            let (_, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
            if has_pi {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let h = draft.publish();
            let mut list = *guard.read(&self.bucket_head);
            list.push_back_container(
                &mut guard,
                &self.waiter_owner,
                &self.waiters,
                &self.waiter_links,
                h,
            );
            *guard.write(&self.bucket_head) = list;
            h
        };
        // `LockLevel::FutexBucket` is now dropped before blocking!

        if !mem.still_current() {
            let (was_woken, _) = self.unqueue_waiter(waiter_handle, thread);
            return if was_woken {
                Ok(())
            } else {
                Err(FutexError::WouldFault(uaddr))
            };
        }

        // Persist armed absolute deadline in RestartRecord BEFORE blocking.
        if let Some(dl) = deadline {
            let rec = tasks.restart_record_mut(owner);
            rec.set_deadline(dl);
        }

        // Wait via WaitKind::Interruptible until woken, timed out, or interrupted.
        let wait_res = loop {
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            let ticket = tasks.prepare_wait(task);
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            match tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, deadline) {
                WaitResult::Woken => {
                    if self.is_waiter_woken(waiter_handle) {
                        break WaitResult::Woken;
                    }
                }
                other => break other,
            }
        };

        // Always unqueue (handling concurrent wake or requeue!) and free waiter row.
        let (was_woken, final_key) = self.unqueue_waiter(waiter_handle, thread);

        if was_woken {
            if deadline.is_some() {
                tasks.restart_record_mut(owner).clear_deadline();
            }
            return Ok(());
        }

        match wait_res {
            WaitResult::Woken => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Ok(())
            }
            WaitResult::TimedOut => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Err(FutexError::Errno(Errno::ETIMEDOUT))
            }
            WaitResult::InterruptedBySignal => Err(FutexError::Errno(Errno::EINTR)),
            WaitResult::InterruptedByStop => {
                let rec = tasks.restart_record_mut(owner);
                rec.flags |= RESTART_FLAG_ACTIVE;
                rec.restart_kind = RestartKind::StopTheWorld.to_u32();
                rec.set_bypass_seccomp(true);
                if let Some(dl) = deadline {
                    rec.set_deadline(dl);
                }
                // Preserve possibly-requeued futex key for transparent restart while
                // keeping the guest virtual `uaddr` intact for `FutexKey::Shared`.
                let k = final_key.unwrap_or(key);
                rec.args[0] = match k {
                    FutexKey::Private {
                        uaddr: final_uaddr, ..
                    }
                    | FutexKey::SharedPrivate {
                        uaddr: final_uaddr, ..
                    } => final_uaddr,
                    FutexKey::Shared { .. } | FutexKey::SharedAnon { .. } if k == key => uaddr,
                    FutexKey::Shared { offset, .. } | FutexKey::SharedAnon { offset, .. } => offset,
                };
                rec.args[1] = k.addr();
                rec.args[3] = bitset as u64;
                rec.pinned_aux = k.id();
                Err(FutexError::InterruptedForStop)
            }
        }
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

    /// `FUTEX_WAKE`: wake up to `max_wake` waiters parked on `key`.
    pub fn futex_wake(
        &self,
        tasks: &TaskTables,
        key: FutexKey,
        max_wake: u32,
    ) -> Result<u32, FutexError> {
        self.futex_wake_bitset(tasks, key, max_wake, FUTEX_BITSET_MATCH_ANY)
    }

    /// `FUTEX_WAKE_BITSET`: wake up to `max_wake` waiters parked on `key` whose
    /// wait bitset intersects `bitset`, returning the count of woken waiters.
    pub fn futex_wake_bitset(
        &self,
        tasks: &TaskTables,
        key: FutexKey,
        max_wake: u32,
        bitset: u32,
    ) -> Result<u32, FutexError> {
        if bitset == 0 || (key.addr() & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }
        if max_wake == 0 {
            return Ok(0);
        }

        let bucket_idx = self.bucket_index(key);
        let mut to_wake = Vec::new();
        let woken = {
            let mut guard = self.lock_bucket(bucket_idx);
            let (_, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
            if has_pi {
                return Err(FutexError::Errno(Errno::EINVAL));
            }
            self.wake_in_locked_bucket(&mut guard, key, max_wake, bitset, &mut to_wake)
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(woken)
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

    /// `FUTEX_REQUEUE`: wake up to `max_wake` waiters on `key1` and move up to
    /// `max_requeue` remaining waiters from `key1` to `key2`, returning the
    /// number of waiters **woken** (Linux `FUTEX_REQUEUE` semantics).
    pub fn futex_requeue(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            key1.addr(),
            key2,
            max_wake,
            max_requeue,
            None,
            None::<&NoopFutexMem>,
        )?;
        Ok(res.woken)
    }

    /// `FUTEX_CMP_REQUEUE`: atomically verify `*uaddr1 == expected_val` under
    /// ascending bucket lock(s), wake up to `max_wake` waiters on `key1`, move
    /// up to `max_requeue` remaining waiters from `key1` to `key2`, and return
    /// `woken + requeued` (Linux `FUTEX_CMP_REQUEUE` semantics).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_cmp_requeue(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            key1.addr(),
            key2,
            max_wake,
            max_requeue,
            Some(expected_val),
            Some(mem),
        )?;
        Ok(res.total())
    }

    /// `FUTEX_CMP_REQUEUE` with an explicit guest `uaddr1` (for [`FutexKey::Shared`]).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_cmp_requeue_at(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        let res = self.futex_requeue_impl(
            tasks,
            key1,
            uaddr1,
            key2,
            max_wake,
            max_requeue,
            Some(expected_val),
            Some(mem),
        )?;
        Ok(res.total())
    }

    /// Detailed variant returning separate `(woken, requeued)` counts.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_requeue_detailed(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: Option<u32>,
        mem: Option<&impl GuestFutexMemory>,
    ) -> Result<FutexRequeueResult, FutexError> {
        self.futex_requeue_impl(
            tasks,
            key1,
            uaddr1,
            key2,
            max_wake,
            max_requeue,
            expected_val,
            mem,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn futex_requeue_impl<M: GuestFutexMemory>(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        uaddr1: u64,
        key2: FutexKey,
        max_wake: u32,
        max_requeue: u32,
        expected_val: Option<u32>,
        mem: Option<&M>,
    ) -> Result<FutexRequeueResult, FutexError> {
        if (key1.addr() & 3) != 0 || (key2.addr() & 3) != 0 || (uaddr1 & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }
        // The caller may hold a lower lock (`AddressSpaceActive` shared, pinning the
        // word's backing); `WouldFault` drops only the bucket locks taken here.
        let entry_locks = held_lock_count();

        let idx1 = self.bucket_index(key1);
        let idx2 = self.bucket_index(key2);
        let mut to_wake = Vec::new();

        let res = if idx1 == idx2 {
            // Single bucket lock when both keys hash to the same bucket.
            let mut guard = self.lock_bucket(idx1);
            if let (Some(exp), Some(m)) = (expected_val, mem) {
                match m.load_u32_nonfaulting(uaddr1) {
                    Ok(actual) if actual == exp => {}
                    Ok(_) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EAGAIN));
                    }
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr1));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let (_, has_pi1) = self.bucket_key_waiter_kinds(&guard, key1);
            let (_, has_pi2) = self.bucket_key_waiter_kinds(&guard, key2);
            if has_pi1 || has_pi2 {
                drop(guard);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let mut list = *guard.read(&self.bucket_head);
            let mut remaining = list.len();
            let mut cur = list.head;
            let mut woken = 0u32;
            let mut requeued = 0u32;

            while cur.is_valid() && remaining > 0 && (woken < max_wake || requeued < max_requeue) {
                remaining -= 1;
                let next = self
                    .waiter_links
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);

                let matches = self
                    .waiter_state
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .is_ok_and(|st| st.matches_key(key1));

                if matches {
                    if woken < max_wake {
                        let task = self
                            .waiter_state
                            .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                            .expect("waiter owned by bucket")
                            .task;
                        list.remove_container(
                            &mut guard,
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
                    } else if requeued < max_requeue {
                        if key1 != key2 {
                            self.waiter_state
                                .write(&mut guard, &self.waiter_owner, &self.waiters, cur)
                                .set_key(key2);
                            // Move to tail of same bucket to preserve FIFO order at `key2`.
                            list.remove_container(
                                &mut guard,
                                &self.waiter_owner,
                                &self.waiters,
                                &self.waiter_links,
                                cur,
                            );
                            list.push_back_container(
                                &mut guard,
                                &self.waiter_owner,
                                &self.waiters,
                                &self.waiter_links,
                                cur,
                            );
                        }
                        requeued += 1;
                    }
                }
                cur = next;
            }
            *guard.write(&self.bucket_head) = list;
            FutexRequeueResult { woken, requeued }
        } else {
            // Distinct buckets: acquire strictly in ascending bucket-index order!
            let b1 = self.bucket_handles[idx1];
            let b2 = self.bucket_handles[idx2];
            let (mut g_lo, mut g_hi) = self
                .bucket_lock
                .try_write_pair_checked(&self.buckets, b1, b2)
                .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                .expect("pre-allocated futex buckets must stay live");

            if let (Some(exp), Some(m)) = (expected_val, mem) {
                match m.load_u32_nonfaulting(uaddr1) {
                    Ok(actual) if actual == exp => {}
                    Ok(_) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EAGAIN));
                    }
                    Err(FutexMemError::WouldFault) => {
                        drop(g_hi);
                        drop(g_lo);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr1));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(g_hi);
                        drop(g_lo);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let (g_src, g_dst) = if b1.index < b2.index {
                (&mut g_lo, &mut g_hi)
            } else {
                (&mut g_hi, &mut g_lo)
            };
            debug_assert_eq!(g_src.handle(), b1);
            debug_assert_eq!(g_dst.handle(), b2);

            let (_, has_pi1) = self.bucket_key_waiter_kinds(g_src, key1);
            let (_, has_pi2) = self.bucket_key_waiter_kinds(g_dst, key2);
            if has_pi1 || has_pi2 {
                drop(g_hi);
                drop(g_lo);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let mut src_list = *g_src.read(&self.bucket_head);
            let mut dst_list = *g_dst.read(&self.bucket_head);
            let mut cur = src_list.head;
            let mut woken = 0u32;
            let mut requeued = 0u32;

            while cur.is_valid() && (woken < max_wake || requeued < max_requeue) {
                let next = self
                    .waiter_links
                    .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);

                let matches = self
                    .waiter_state
                    .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                    .is_ok_and(|st| st.matches_key(key1));

                if matches {
                    if woken < max_wake {
                        let task = self
                            .waiter_state
                            .try_read_from_write(g_src, &self.waiter_owner, &self.waiters, cur)
                            .expect("waiter owned by src bucket")
                            .task;
                        src_list.remove_container(
                            g_src,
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
                    } else if requeued < max_requeue {
                        // Detach from src bucket, attach to dst bucket, update key!
                        src_list.remove_container(
                            g_src,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        dst_list.push_back_container(
                            g_dst,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            cur,
                        );
                        self.waiter_state
                            .write(g_dst, &self.waiter_owner, &self.waiters, cur)
                            .set_key(key2);
                        requeued += 1;
                    }
                }
                cur = next;
            }

            *g_src.write(&self.bucket_head) = src_list;
            *g_dst.write(&self.bucket_head) = dst_list;
            FutexRequeueResult { woken, requeued }
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(res)
    }

    /// `FUTEX_WAKE_OP`: atomically apply the operation encoded in `val3` to the
    /// guest word at `key2.addr()`, wake up to `max_wake1` waiters on `key1`,
    /// and if the old value of `*uaddr2` satisfies the signed comparison in
    /// `val3`, also wake up to `max_wake2` waiters on `key2`.
    ///
    /// Returns the total number of woken waiters (`woken1 + woken2`).
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wake_op(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        max_wake1: u32,
        max_wake2: u32,
        val3: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        self.futex_wake_op_at(
            tasks,
            key1,
            key2,
            key2.addr(),
            max_wake1,
            max_wake2,
            val3,
            mem,
        )
    }

    /// `FUTEX_WAKE_OP` with an explicit guest `uaddr2` (needed when `key2` is
    /// [`FutexKey::Shared`] whose virtual `uaddr2` differs from `offset`).
    ///
    /// Acquires bucket lock(s) in deterministic ascending bucket-index order
    /// (single bucket lock when both keys hash to the same bucket). If
    /// `mem` returns [`FutexMemError::WouldFault`], all bucket locks are
    /// dropped first before returning `Err(FutexError::WouldFault(uaddr2))`.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_wake_op_at(
        &self,
        tasks: &TaskTables,
        key1: FutexKey,
        key2: FutexKey,
        uaddr2: u64,
        max_wake1: u32,
        max_wake2: u32,
        val3: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<u32, FutexError> {
        if (key1.addr() & 3) != 0 || (key2.addr() & 3) != 0 || (uaddr2 & 3) != 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let op_raw = (val3 >> 28) & 0xf;
        let op = op_raw & 0x7;
        let cmp = (val3 >> 24) & 0xf;
        if op > FUTEX_OP_XOR || cmp > FUTEX_OP_CMP_GE {
            return Err(FutexError::Errno(Errno::ENOSYS));
        }

        // Linux 12-bit signed sign-extension:
        //   oparg  = (int)(val3 << 8) >> 20
        //   cmparg = (int)(val3 << 20) >> 20
        let mut oparg = ((val3 << 8) as i32) >> 20;
        let cmparg = ((val3 << 20) as i32) >> 20;
        if (op_raw & FUTEX_OP_OPARG_SHIFT) != 0 {
            oparg = (1u32 << ((oparg as u32) & 31)) as i32;
        }
        let oparg_u32 = oparg as u32;

        let entry_locks = held_lock_count();
        let idx1 = self.bucket_index(key1);
        let idx2 = self.bucket_index(key2);
        let mut to_wake = Vec::new();

        let woken_total = if idx1 == idx2 {
            let mut guard = self.lock_bucket(idx1);
            if self.bucket_key_waiter_kinds(&guard, key1).1
                || self.bucket_key_waiter_kinds(&guard, key2).1
            {
                drop(guard);
                return Err(FutexError::Errno(Errno::EINVAL));
            }
            let oldval = match apply_futex_wake_op_atomic(mem, uaddr2, op, oparg_u32) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr2));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let woken1 = self.wake_in_locked_bucket(
                &mut guard,
                key1,
                max_wake1,
                FUTEX_BITSET_MATCH_ANY,
                &mut to_wake,
            );
            let woken2 = if eval_futex_wake_op_cmp(cmp, oldval, cmparg) {
                self.wake_in_locked_bucket(
                    &mut guard,
                    key2,
                    max_wake2,
                    FUTEX_BITSET_MATCH_ANY,
                    &mut to_wake,
                )
            } else {
                0
            };
            woken1.saturating_add(woken2)
        } else {
            let b1 = self.bucket_handles[idx1];
            let b2 = self.bucket_handles[idx2];
            let (mut g_lo, mut g_hi) = self
                .bucket_lock
                .try_write_pair_checked(&self.buckets, b1, b2)
                .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                .expect("pre-allocated futex buckets must stay live");
            let (has_pi_1, has_pi_2) = if b1.index < b2.index {
                (
                    self.bucket_key_waiter_kinds(&g_lo, key1).1,
                    self.bucket_key_waiter_kinds(&g_hi, key2).1,
                )
            } else {
                (
                    self.bucket_key_waiter_kinds(&g_hi, key1).1,
                    self.bucket_key_waiter_kinds(&g_lo, key2).1,
                )
            };
            if has_pi_1 || has_pi_2 {
                drop(g_hi);
                drop(g_lo);
                return Err(FutexError::Errno(Errno::EINVAL));
            }

            let oldval = match apply_futex_wake_op_atomic(mem, uaddr2, op, oparg_u32) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(g_hi);
                    drop(g_lo);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr2));
                }
                Err(FutexMemError::Fault) => {
                    drop(g_hi);
                    drop(g_lo);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(g_hi);
                    drop(g_lo);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let (g1, g2) = if b1.index < b2.index {
                (&mut g_lo, &mut g_hi)
            } else {
                (&mut g_hi, &mut g_lo)
            };
            debug_assert_eq!(g1.handle(), b1);
            debug_assert_eq!(g2.handle(), b2);

            let woken1 = self.wake_in_locked_bucket(
                g1,
                key1,
                max_wake1,
                FUTEX_BITSET_MATCH_ANY,
                &mut to_wake,
            );
            let woken2 = if eval_futex_wake_op_cmp(cmp, oldval, cmparg) {
                self.wake_in_locked_bucket(
                    g2,
                    key2,
                    max_wake2,
                    FUTEX_BITSET_MATCH_ANY,
                    &mut to_wake,
                )
            } else {
                0
            };
            woken1.saturating_add(woken2)
        };

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        Ok(woken_total)
    }

    // =========================================================================
    // Priority-Inheritance Futex Operations (`FUTEX_LOCK_PI`/`UNLOCK_PI`/`TRYLOCK_PI`)
    // =========================================================================

    /// Phase 1 of `FUTEX_LOCK_PI`: atomically inspect/CAS `*uaddr` under
    /// `LockLevel::FutexBucket`, either acquiring immediately or setting
    /// `FUTEX_WAITERS` and enqueueing a PI waiter.
    ///
    /// Caller may hold `LockLevel::AddressSpaceActive` shared (100 < 140) so
    /// `mem` can perform lock-free atomic loads/CAS without CoW races. Never
    /// blocks; if `PiLockBegin::Queued(h)` is returned, drop all locks and call
    /// [`Self::futex_lock_pi_wait`].
    #[allow(clippy::too_many_arguments)]
    pub fn futex_lock_pi_begin(
        &self,
        owner: &PrivateOwner<Task>,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
        thread: &mut RegisteredThread,
    ) -> Result<PiLockBegin, FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let task = owner.handle();
        let bucket_idx = self.bucket_index(key);

        let mut draft = self
            .waiters
            .alloc_draft(thread)
            .map_err(|_| FutexError::Errno(Errno::ENOMEM))?;
        self.waiter_state
            .init(&mut draft, FutexWaiterState::from_pi_key(key, tid, task));
        self.waiter_links.init(&mut draft, ListLinks::unlinked());
        self.waiter_woken
            .init(&draft, |w| w.store(0, Ordering::Relaxed));

        let mut guard = self.lock_bucket(bucket_idx);
        let (has_ordinary, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
        if has_ordinary {
            drop(guard);
            drop(draft);
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    drop(draft);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    drop(draft);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let owner_tid = uval & FUTEX_TID_MASK;
            if owner_tid == tid {
                drop(guard);
                drop(draft);
                return Err(FutexError::Errno(ERRNO_EDEADLK));
            }

            if owner_tid == 0 {
                let new_val =
                    tid | (uval & FUTEX_OWNER_DIED) | if has_pi { FUTEX_WAITERS } else { 0 };
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                    Ok(Ok(_)) => {
                        drop(guard);
                        drop(draft);
                        return Ok(PiLockBegin::Acquired);
                    }
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        drop(draft);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            if (uval & FUTEX_WAITERS) == 0 {
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, uval | FUTEX_WAITERS) {
                    Ok(Ok(_)) => {}
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        drop(guard);
                        drop(draft);
                        debug_assert_eq!(held_lock_count(), entry_locks);
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(FutexMemError::Fault) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EFAULT));
                    }
                    Err(FutexMemError::Unaligned) => {
                        drop(guard);
                        drop(draft);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                }
            }

            let h = draft.publish();
            let mut list = *guard.read(&self.bucket_head);
            list.push_back_container(
                &mut guard,
                &self.waiter_owner,
                &self.waiters,
                &self.waiter_links,
                h,
            );
            *guard.write(&self.bucket_head) = list;
            drop(guard);
            return Ok(PiLockBegin::Queued(h));
        }
    }

    /// Phase 2 of `FUTEX_LOCK_PI`: block with zero kernel locks held until
    /// `FUTEX_UNLOCK_PI` transfers ownership, the deadline expires, or a
    /// signal/stop interrupts the wait.
    #[allow(clippy::too_many_arguments)]
    pub fn futex_lock_pi_wait(
        &self,
        tasks: &TaskTables,
        owner: &mut PrivateOwner<Task>,
        waiter_handle: Handle<FutexWaiterKind>,
        key: FutexKey,
        uaddr: u64,
        deadline: Option<Deadline>,
        thread: &mut RegisteredThread,
    ) -> Result<(), FutexError> {
        debug_assert_eq!(held_lock_count(), 0);
        let task = owner.handle();

        if let Some(dl) = deadline {
            tasks.restart_record_mut(owner).set_deadline(dl);
        }

        let wait_res = loop {
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            let ticket = tasks.prepare_wait(task);
            if self.is_waiter_woken(waiter_handle) {
                break WaitResult::Woken;
            }
            match tasks.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, deadline) {
                WaitResult::Woken => {
                    if self.is_waiter_woken(waiter_handle) {
                        break WaitResult::Woken;
                    }
                }
                other => break other,
            }
        };

        let (was_woken, final_key) = self.unqueue_waiter(waiter_handle, thread);

        if was_woken {
            if deadline.is_some() {
                tasks.restart_record_mut(owner).clear_deadline();
            }
            return Ok(());
        }

        match wait_res {
            WaitResult::Woken => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Ok(())
            }
            WaitResult::TimedOut => {
                if deadline.is_some() {
                    tasks.restart_record_mut(owner).clear_deadline();
                }
                Err(FutexError::Errno(Errno::ETIMEDOUT))
            }
            WaitResult::InterruptedBySignal => Err(FutexError::Errno(Errno::EINTR)),
            WaitResult::InterruptedByStop => {
                let rec = tasks.restart_record_mut(owner);
                rec.flags |= RESTART_FLAG_ACTIVE;
                rec.restart_kind = RestartKind::StopTheWorld.to_u32();
                rec.set_bypass_seccomp(true);
                if let Some(dl) = deadline {
                    rec.set_deadline(dl);
                }
                let k = final_key.unwrap_or(key);
                rec.args[0] = match k {
                    FutexKey::Private {
                        uaddr: final_uaddr, ..
                    }
                    | FutexKey::SharedPrivate {
                        uaddr: final_uaddr, ..
                    } => final_uaddr,
                    FutexKey::Shared { .. } | FutexKey::SharedAnon { .. } if k == key => uaddr,
                    FutexKey::Shared { offset, .. } | FutexKey::SharedAnon { offset, .. } => offset,
                };
                rec.args[1] = k.addr();
                rec.pinned_aux = k.id();
                Err(FutexError::InterruptedForStop)
            }
        }
    }

    /// `FUTEX_TRYLOCK_PI`: non-blocking PI acquire under `LockLevel::FutexBucket`.
    /// Caller may hold `LockLevel::AddressSpaceActive` shared (100 < 140).
    pub fn futex_trylock_pi_at(
        &self,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<(), FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let bucket_idx = self.bucket_index(key);
        let guard = self.lock_bucket(bucket_idx);
        let (has_ordinary, has_pi) = self.bucket_key_waiter_kinds(&guard, key);
        if has_ordinary {
            drop(guard);
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            let owner_tid = uval & FUTEX_TID_MASK;
            if owner_tid == tid {
                drop(guard);
                return Err(FutexError::Errno(ERRNO_EDEADLK));
            }
            if owner_tid != 0 {
                drop(guard);
                return Err(FutexError::Errno(Errno::EAGAIN));
            }

            let new_val = tid | (uval & FUTEX_OWNER_DIED) | if has_pi { FUTEX_WAITERS } else { 0 };
            match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                Ok(Ok(_)) => {
                    drop(guard);
                    return Ok(());
                }
                Ok(Err(_)) => continue,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            }
        }
    }

    /// `FUTEX_UNLOCK_PI`: release PI futex owned by `caller_tid`, handing off
    /// ownership to the next queued PI waiter (if any) and returning its task
    /// handle so the caller can wake it after dropping `AddressSpaceActive`.
    pub fn futex_unlock_pi_at(
        &self,
        key: FutexKey,
        uaddr: u64,
        caller_tid: u32,
        mem: &impl GuestFutexMemory,
    ) -> Result<Option<Handle<Task>>, FutexError> {
        let tid = caller_tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || tid == 0 {
            return Err(FutexError::Errno(Errno::EINVAL));
        }

        let entry_locks = held_lock_count();
        let bucket_idx = self.bucket_index(key);
        let mut guard = self.lock_bucket(bucket_idx);

        // Scan waiters on `key`: reject if any ordinary waiter exists; find first
        // PI waiter and whether another PI waiter follows it.
        let mut first_pi: Option<(Handle<FutexWaiterKind>, u32, Handle<Task>)> = None;
        let mut has_more_pi = false;
        {
            let mut cur = guard.read(&self.bucket_head).head;
            while cur.is_valid() {
                let next = self
                    .waiter_links
                    .try_read_from_write(&guard, &self.waiter_owner, &self.waiters, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Ok(st) = self.waiter_state.try_read_from_write(
                    &guard,
                    &self.waiter_owner,
                    &self.waiters,
                    cur,
                ) && st.matches_key(key)
                {
                    if !st.is_pi() {
                        drop(guard);
                        return Err(FutexError::Errno(Errno::EINVAL));
                    }
                    if first_pi.is_none() {
                        first_pi = Some((cur, st.pi_waiter_tid(), st.task));
                    } else {
                        has_more_pi = true;
                    }
                }
                cur = next;
            }
        }

        loop {
            let uval = match mem.load_u32_nonfaulting(uaddr) {
                Ok(v) => v,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            };

            if (uval & FUTEX_TID_MASK) != tid {
                drop(guard);
                return Err(FutexError::Errno(Errno::EPERM));
            }

            let new_val = match first_pi {
                Some((_, next_tid, _)) => next_tid | if has_more_pi { FUTEX_WAITERS } else { 0 },
                None => 0,
            };

            match mem.cmpxchg_u32_nonfaulting(uaddr, uval, new_val) {
                Ok(Ok(_)) => {
                    if let Some((waiter_h, _, waiter_task)) = first_pi {
                        let mut list = *guard.read(&self.bucket_head);
                        list.remove_container(
                            &mut guard,
                            &self.waiter_owner,
                            &self.waiters,
                            &self.waiter_links,
                            waiter_h,
                        );
                        *guard.write(&self.bucket_head) = list;
                        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, waiter_h) {
                            flag.store(1, Ordering::Release);
                        }
                        drop(guard);
                        return Ok(Some(waiter_task));
                    }
                    drop(guard);
                    return Ok(None);
                }
                Ok(Err(_)) => continue,
                Err(FutexMemError::WouldFault) => {
                    drop(guard);
                    debug_assert_eq!(held_lock_count(), entry_locks);
                    return Err(FutexError::WouldFault(uaddr));
                }
                Err(FutexMemError::Fault) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EFAULT));
                }
                Err(FutexMemError::Unaligned) => {
                    drop(guard);
                    return Err(FutexError::Errno(Errno::EINVAL));
                }
            }
        }
    }

    fn find_first_pi_waiter_in_bucket(
        &self,
        guard: &RowWriteGuard<'_, FutexBucketKind>,
        key: FutexKey,
    ) -> (Option<PiWaiterEntry>, bool) {
        let mut first_pi: Option<PiWaiterEntry> = None;
        let mut has_more_pi = false;
        let mut cur = guard.read(&self.bucket_head).head;
        while cur.is_valid() {
            let next = self
                .waiter_links
                .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(st) =
                self.waiter_state
                    .try_read_from_write(guard, &self.waiter_owner, &self.waiters, cur)
                && st.matches_key(key)
                && st.is_pi()
            {
                if first_pi.is_none() {
                    first_pi = Some(PiWaiterEntry {
                        waiter: cur,
                        tid: st.pi_waiter_tid(),
                        task: st.task,
                    });
                } else {
                    has_more_pi = true;
                }
            }
            cur = next;
        }
        (first_pi, has_more_pi)
    }

    fn dequeue_pi_waiter_in_bucket(
        &self,
        guard: &mut RowWriteGuard<'_, FutexBucketKind>,
        waiter_h: Handle<FutexWaiterKind>,
    ) {
        let mut list = *guard.read(&self.bucket_head);
        list.remove_container(
            guard,
            &self.waiter_owner,
            &self.waiters,
            &self.waiter_links,
            waiter_h,
        );
        *guard.write(&self.bucket_head) = list;
        if let Some(flag) = self.waiter_woken.get_guarded(&self.waiters, waiter_h) {
            flag.store(1, Ordering::Release);
        }
    }

    /// Mark a single robust futex word as `FUTEX_OWNER_DIED` if currently owned
    /// by `tid`, and dequeue up to one waiter on `key` (or `alt_key`, e.g.
    /// `FutexKey::Private` for `MAP_PRIVATE` robust futexes), returning it for
    /// the caller to wake after releasing `AddressSpaceActive`.
    ///
    /// Handles both ordinary robust futexes and PI robust futexes: when a PI
    /// waiter is queued on `key` or `alt_key`, atomically hands ownership to
    /// `next_tid | FUTEX_OWNER_DIED | (FUTEX_WAITERS if more PI waiters)` and
    /// dequeues that PI waiter.
    ///
    /// Safe to call while holding `LockLevel::AddressSpaceActive` shared (100 < 140).
    pub fn mark_robust_futex_died_locked(
        &self,
        tid: u32,
        key: FutexKey,
        alt_key: Option<FutexKey>,
        is_pi: bool,
        uaddr: u64,
        mem: &impl GuestFutexMemory,
    ) -> Result<(bool, Option<Handle<Task>>), FutexError> {
        let target_tid = tid & FUTEX_TID_MASK;
        if (key.addr() & 3) != 0 || (uaddr & 3) != 0 || target_tid == 0 {
            return Ok((false, None));
        }

        let entry_locks = held_lock_count();
        let idx1 = self.bucket_index(key);
        let alt = alt_key.filter(|k| *k != key);
        let idx2 = alt.map(|k| self.bucket_index(k));

        let run_cas = |g1: &mut RowWriteGuard<'_, FutexBucketKind>,
                       g2: Option<&mut RowWriteGuard<'_, FutexBucketKind>>|
         -> Result<(bool, Option<Handle<Task>>), FutexError> {
            let (pi_from_primary, first_pi, has_more_pi) = {
                let (fp1, more1) = self.find_first_pi_waiter_in_bucket(g1, key);
                if fp1.is_some() {
                    (true, fp1, more1)
                } else if let Some(ak) = alt {
                    let (fp2, more2) = match g2.as_deref() {
                        Some(g_alt) => self.find_first_pi_waiter_in_bucket(g_alt, ak),
                        None => self.find_first_pi_waiter_in_bucket(g1, ak),
                    };
                    (false, fp2, more2)
                } else {
                    (true, None, false)
                }
            };

            loop {
                let uval = match mem.load_u32_nonfaulting(uaddr) {
                    Ok(v) => v,
                    Err(FutexMemError::WouldFault) => {
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(_) => return Ok((false, None)),
                };
                if (uval & FUTEX_TID_MASK) != target_tid {
                    return Ok((false, None));
                }
                let nval = if let Some(pi) = first_pi {
                    pi.tid | FUTEX_OWNER_DIED | if has_more_pi { FUTEX_WAITERS } else { 0 }
                } else if is_pi {
                    FUTEX_OWNER_DIED
                } else {
                    (uval & FUTEX_WAITERS) | FUTEX_OWNER_DIED
                };
                match mem.cmpxchg_u32_nonfaulting(uaddr, uval, nval) {
                    Ok(Ok(_)) => {
                        if let Some(pi) = first_pi {
                            if pi_from_primary {
                                self.dequeue_pi_waiter_in_bucket(g1, pi.waiter);
                            } else if let Some(g_alt) = g2 {
                                self.dequeue_pi_waiter_in_bucket(g_alt, pi.waiter);
                            } else {
                                self.dequeue_pi_waiter_in_bucket(g1, pi.waiter);
                            }
                            return Ok((true, Some(pi.task)));
                        }
                        if is_pi {
                            return Ok((true, None));
                        }
                        let mut to_wake = Vec::new();
                        let _ = self.wake_in_locked_bucket(
                            g1,
                            key,
                            1,
                            FUTEX_BITSET_MATCH_ANY,
                            &mut to_wake,
                        );
                        if to_wake.is_empty()
                            && let Some(ak) = alt
                        {
                            if let Some(g_alt) = g2 {
                                let _ = self.wake_in_locked_bucket(
                                    g_alt,
                                    ak,
                                    1,
                                    FUTEX_BITSET_MATCH_ANY,
                                    &mut to_wake,
                                );
                            } else {
                                let _ = self.wake_in_locked_bucket(
                                    g1,
                                    ak,
                                    1,
                                    FUTEX_BITSET_MATCH_ANY,
                                    &mut to_wake,
                                );
                            }
                        }
                        return Ok((true, to_wake.pop()));
                    }
                    Ok(Err(_)) => continue,
                    Err(FutexMemError::WouldFault) => {
                        return Err(FutexError::WouldFault(uaddr));
                    }
                    Err(_) => return Ok((false, None)),
                }
            }
        };

        let result = match idx2 {
            Some(i2) if i2 != idx1 => {
                let b1 = self.bucket_handles[idx1];
                let b2 = self.bucket_handles[i2];
                let (mut g_lo, mut g_hi) = self
                    .bucket_lock
                    .try_write_pair_checked(&self.buckets, b1, b2)
                    .expect("ascending bucket pair lock must follow LockLevel::FutexBucket order")
                    .expect("pre-allocated futex buckets must stay live");
                let r = if b1.index < b2.index {
                    run_cas(&mut g_lo, Some(&mut g_hi))
                } else {
                    run_cas(&mut g_hi, Some(&mut g_lo))
                };
                drop(g_hi);
                drop(g_lo);
                r
            }
            _ => {
                let mut guard = self.lock_bucket(idx1);
                let r = run_cas(&mut guard, None);
                drop(guard);
                r
            }
        };
        debug_assert_eq!(held_lock_count(), entry_locks);
        result
    }

    // =========================================================================
    // Robust Futex List Exit Cleanup (`exit_robust_list`)
    // =========================================================================

    /// Walk a dying thread's registered robust futex list (up to
    /// [`ROBUST_LIST_LIMIT`] = 2048 entries, including `list_op_pending`),
    /// atomically set [`FUTEX_OWNER_DIED`] on each futex word owned by `tid`,
    /// and wake 1 waiter on each affected futex (defaulting to
    /// [`FutexKey::Private`] in `address_space`).
    pub fn exit_robust_list(
        &self,
        tasks: &TaskTables,
        tid: u32,
        address_space: Handle<AddressSpace>,
        robust: RobustListState,
        mem: &impl GuestFutexMemory,
    ) -> RobustListExitReport {
        self.exit_robust_list_with_hooks(
            tasks,
            tid,
            robust,
            mem,
            |uaddr| {
                Ok(FutexKey::Private {
                    address_space,
                    uaddr,
                })
            },
            |_uaddr| Err(Errno::EFAULT),
        )
    }

    /// Full-featured [`Self::exit_robust_list`] accepting a custom `resolve_key`
    /// callback (supporting both private and shared-memory robust mutexes) and
    /// a `fault_in` callback invoked outside ALL locks whenever guest memory
    /// returns [`FutexMemError::WouldFault`].
    pub fn exit_robust_list_with_hooks(
        &self,
        tasks: &TaskTables,
        tid: u32,
        robust: RobustListState,
        mem: &impl GuestFutexMemory,
        mut resolve_key: impl FnMut(u64) -> Result<FutexKey, Errno>,
        mut fault_in: impl FnMut(u64) -> Result<(), Errno>,
    ) -> RobustListExitReport {
        let mut report = RobustListExitReport::default();
        if !robust.is_active() || tid == 0 {
            return report;
        }
        let head = robust.head;

        // Read `struct robust_list_head { list.next (0), futex_offset (8), list_op_pending (16) }`
        // with ZERO kernel locks held.
        let Ok(mut entry) = load_u64_with_fault(mem, head, &mut fault_in) else {
            return report;
        };
        let Some(offset_addr) = head.checked_add(8) else {
            return report;
        };
        let Ok(futex_offset_raw) = load_u64_with_fault(mem, offset_addr, &mut fault_in) else {
            return report;
        };
        let futex_offset = futex_offset_raw as i64;
        let Some(pending_ptr_addr) = head.checked_add(16) else {
            return report;
        };
        let Ok(pending_raw) = load_u64_with_fault(mem, pending_ptr_addr, &mut fault_in) else {
            return report;
        };
        let pending_addr = pending_raw & !1u64;

        let mut count = 0usize;
        while (entry & !1u64) != head && count < ROBUST_LIST_LIMIT {
            let curr = entry & !1u64;
            if curr == 0 {
                break;
            }
            // Read `next` pointer BEFORE marking FUTEX_OWNER_DIED and waking waiters
            // (a woken waiter could free or mutate this list node immediately).
            let Ok(next_entry) = load_u64_with_fault(mem, curr, &mut fault_in) else {
                break;
            };

            if curr != pending_addr {
                report.entries_walked += 1;
                let uaddr = curr.wrapping_add(futex_offset as u64);
                let (marked, woken) = self.handle_futex_death(
                    tasks,
                    tid,
                    uaddr,
                    mem,
                    &mut resolve_key,
                    &mut fault_in,
                );
                if marked {
                    report.futexes_marked_died += 1;
                }
                report.waiters_woken = report.waiters_woken.saturating_add(woken);
            }

            if (next_entry & !1u64) == curr {
                // Self-loop protection (including PI-bit-toggled self-loops).
                break;
            }
            entry = next_entry;
            count += 1;
        }

        // Handle `list_op_pending` once at the end (covers crash mid-lock/unlock).
        if pending_addr != 0 && pending_addr != head {
            report.entries_walked += 1;
            let uaddr = pending_addr.wrapping_add(futex_offset as u64);
            let (marked, woken) =
                self.handle_futex_death(tasks, tid, uaddr, mem, &mut resolve_key, &mut fault_in);
            if marked {
                report.futexes_marked_died += 1;
            }
            report.waiters_woken = report.waiters_woken.saturating_add(woken);
        }

        report
    }

    fn handle_futex_death(
        &self,
        tasks: &TaskTables,
        tid: u32,
        uaddr: u64,
        mem: &impl GuestFutexMemory,
        resolve_key: &mut impl FnMut(u64) -> Result<FutexKey, Errno>,
        fault_in: &mut impl FnMut(u64) -> Result<(), Errno>,
    ) -> (bool, u32) {
        if (uaddr & 3) != 0 {
            return (false, 0);
        }
        let Ok(key) = resolve_key(uaddr) else {
            return (false, 0);
        };
        let bucket_idx = self.bucket_index(key);
        let target_tid = tid & FUTEX_TID_MASK;

        let mut to_wake = Vec::new();
        let mut marked = false;
        let mut woken = 0u32;

        for _attempt in 0..64 {
            let mut need_fault = false;
            {
                let mut guard = self.lock_bucket(bucket_idx);
                let uval = match mem.load_u32_nonfaulting(uaddr) {
                    Ok(v) => v,
                    Err(FutexMemError::WouldFault) => {
                        need_fault = true;
                        0
                    }
                    Err(_) => return (false, 0),
                };

                if !need_fault {
                    if (uval & FUTEX_TID_MASK) != target_tid {
                        return (false, 0);
                    }
                    let nval = (uval & FUTEX_WAITERS) | FUTEX_OWNER_DIED;
                    match mem.cmpxchg_u32_nonfaulting(uaddr, uval, nval) {
                        Ok(Ok(_prev)) => {
                            marked = true;
                            woken = self.wake_in_locked_bucket(
                                &mut guard,
                                key,
                                1,
                                FUTEX_BITSET_MATCH_ANY,
                                &mut to_wake,
                            );
                            break;
                        }
                        Ok(Err(_actual)) => {
                            // Word changed concurrently; re-check under lock on next iteration.
                            continue;
                        }
                        Err(FutexMemError::WouldFault) => {
                            need_fault = true;
                        }
                        Err(_) => return (false, 0),
                    }
                }
            }
            if need_fault {
                debug_assert_eq!(held_lock_count(), 0);
                if fault_in(uaddr).is_err() {
                    return (false, 0);
                }
            }
        }

        for task in to_wake {
            let _ = tasks.wake_task(task);
        }
        (marked, woken)
    }
}

fn apply_futex_wake_op_atomic(
    mem: &impl GuestFutexMemory,
    uaddr2: u64,
    op: u32,
    oparg: u32,
) -> Result<u32, FutexMemError> {
    let mut cur = mem.load_u32_nonfaulting(uaddr2)?;
    loop {
        let new_val = match op {
            FUTEX_OP_SET => oparg,
            FUTEX_OP_ADD => cur.wrapping_add(oparg),
            FUTEX_OP_OR => cur | oparg,
            FUTEX_OP_ANDN => cur & !oparg,
            FUTEX_OP_XOR => cur ^ oparg,
            _ => unreachable!("FUTEX_WAKE_OP op validated before atomic RMW"),
        };
        match mem.cmpxchg_u32_nonfaulting(uaddr2, cur, new_val)? {
            Ok(prev) => return Ok(prev),
            Err(actual) => cur = actual,
        }
    }
}

#[inline]
fn eval_futex_wake_op_cmp(cmp: u32, oldval: u32, cmparg: i32) -> bool {
    let old = oldval as i32;
    match cmp {
        FUTEX_OP_CMP_EQ => old == cmparg,
        FUTEX_OP_CMP_NE => old != cmparg,
        FUTEX_OP_CMP_LT => old < cmparg,
        FUTEX_OP_CMP_LE => old <= cmparg,
        FUTEX_OP_CMP_GT => old > cmparg,
        FUTEX_OP_CMP_GE => old >= cmparg,
        _ => unreachable!("FUTEX_WAKE_OP cmp validated before comparison"),
    }
}

fn load_u64_with_fault(
    mem: &impl GuestFutexMemory,
    uaddr: u64,
    fault_in: &mut impl FnMut(u64) -> Result<(), Errno>,
) -> Result<u64, Errno> {
    for _ in 0..4 {
        match mem.load_u64_nonfaulting(uaddr) {
            Ok(v) => return Ok(v),
            Err(FutexMemError::WouldFault) => {
                fault_in(uaddr)?;
            }
            Err(FutexMemError::Fault) => return Err(Errno::EFAULT),
            Err(FutexMemError::Unaligned) => return Err(Errno::EINVAL),
        }
    }
    Err(Errno::EFAULT)
}

struct NoopFutexMem;

impl GuestFutexMemory for NoopFutexMem {
    fn load_u32_nonfaulting(&self, _uaddr: u64) -> Result<u32, FutexMemError> {
        Err(FutexMemError::Fault)
    }

    fn cmpxchg_u32_nonfaulting(
        &self,
        _uaddr: u64,
        _expected: u32,
        _desired: u32,
    ) -> Result<Result<u32, u32>, FutexMemError> {
        Err(FutexMemError::Fault)
    }
}
