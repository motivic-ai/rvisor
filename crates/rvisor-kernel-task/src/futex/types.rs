use core::fmt;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::ObjectKind;
use rvisor_kernel_core::kind::{AddressSpace, Task};
use rvisor_kernel_table::{Handle, define_plain};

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
pub(super) const ERRNO_EDEADLK: Errno = Errno(35);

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
    pub(super) struct FutexWaiterState {
        pub(super) key_kind: u32,
        pub(super) bitset: u32,
        pub(super) key_id: u64,
        pub(super) key_addr: u64,
        pub(super) task: Handle<Task>,
    }
}

const _: () = {
    assert!(core::mem::size_of::<FutexWaiterState>() == 32);
};

impl FutexWaiterState {
    #[inline]
    pub(super) fn from_key(key: FutexKey, bitset: u32, task: Handle<Task>) -> Self {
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
    pub(super) fn from_pi_key(key: FutexKey, waiter_tid: u32, task: Handle<Task>) -> Self {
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
    pub(super) const fn is_pi(&self) -> bool {
        (self.key_kind & KEY_FLAG_PI) != 0
    }

    #[inline]
    pub(super) const fn pi_waiter_tid(&self) -> u32 {
        self.bitset & FUTEX_TID_MASK
    }

    #[inline]
    pub(super) fn key(&self) -> FutexKey {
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
    pub(super) fn matches_key(&self, key: FutexKey) -> bool {
        let (kind, id, addr) = key.encode();
        (self.key_kind & KEY_KIND_MASK) == kind && self.key_id == id && self.key_addr == addr
    }

    #[inline]
    pub(super) fn set_key(&mut self, key: FutexKey) {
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
    pub(super) const fn hash_u64(self) -> u64 {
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

/// Non-faulting resident guest atomic-word seam used by [`super::FutexTable`] under
/// [`rvisor_kernel_core::LockLevel::FutexBucket`] (`LockLevel::allows_nonfaulting_guest_access() == true`).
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

/// Error or retry outcome returned by [`super::FutexTable`] operations.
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

/// Detailed counts returned by [`super::FutexTable::futex_requeue_detailed`].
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
pub(super) struct PiWaiterEntry {
    pub(super) waiter: Handle<FutexWaiterKind>,
    pub(super) tid: u32,
    pub(super) task: Handle<Task>,
}

/// Summary of work performed by [`super::FutexTable::exit_robust_list`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct RobustListExitReport {
    /// Number of list entries (including `list_op_pending`) inspected.
    pub entries_walked: usize,
    /// Number of futex words owned by the exiting TID marked with `FUTEX_OWNER_DIED`.
    pub futexes_marked_died: usize,
    /// Total waiting tasks woken across affected futexes.
    pub waiters_woken: u32,
}
