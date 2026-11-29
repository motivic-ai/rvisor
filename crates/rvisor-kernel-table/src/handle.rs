//! Typed 8-byte table handles (`Handle<K>`) and atomic handle cells (`AtomicHandle<K>`).
//!
//! A [`Handle<K>`] is local to its [`TableSet`](crate::TableSet). It occupies
//! exactly 8 bytes (`#[repr(C)] { index: u32, generation: u32 }`) with zero
//! padding bytes. Live handles always carry an **odd** generation; `generation == 0`
//! (even) represents [`Handle::INVALID`].

use core::cmp::Ordering as CmpOrdering;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_core::ObjectKind;

use crate::plain::{__seal, AtomicRow, DirectMapSafe, Plain, sealed};

/// Typed 8-byte handle referencing a row of kind `K` within its table set.
///
/// Layout is guaranteed `#[repr(C)]` with `size_of::<Handle<K>>() == 8` and
/// zero padding bytes.
#[repr(C)]
pub struct Handle<K: ObjectKind> {
    pub index: u32,
    pub generation: u32,
    _kind: PhantomData<fn() -> K>,
}

const _: () = {
    assert!(core::mem::size_of::<Handle<rvisor_kernel_core::kind::Task>>() == 8);
    assert!(core::mem::align_of::<Handle<rvisor_kernel_core::kind::Task>>() == 4);
};

impl<K: ObjectKind> Handle<K> {
    /// Sentinel invalid / null handle (`index = 0, generation = 0`).
    ///
    /// Because live rows always carry odd generations, `INVALID` never resolves
    /// to any live row.
    pub const INVALID: Self = Self {
        index: 0,
        generation: 0,
        _kind: PhantomData,
    };

    /// Construct a handle from raw `index` and `generation` fields.
    #[inline]
    pub const fn from_raw_parts(index: u32, generation: u32) -> Self {
        Self {
            index,
            generation,
            _kind: PhantomData,
        }
    }

    /// Returns `true` if the handle is syntactically non-null (odd generation).
    ///
    /// Note: this does not check table liveness; call `Table::resolve` to
    /// verify the row is still live at this generation.
    #[inline]
    pub const fn is_valid(self) -> bool {
        (self.generation & 1) == 1
    }

    /// Returns `true` if `self == Self::INVALID`.
    #[inline]
    pub const fn is_invalid(self) -> bool {
        self.generation == 0 && self.index == 0
    }

    /// Pack `(index, generation)` into a `u64` for atomic cell storage.
    #[inline]
    pub const fn to_u64(self) -> u64 {
        ((self.generation as u64) << 32) | (self.index as u64)
    }

    /// Unpack a `u64` produced by [`Self::to_u64`].
    #[inline]
    pub const fn from_u64(raw: u64) -> Self {
        Self {
            index: raw as u32,
            generation: (raw >> 32) as u32,
            _kind: PhantomData,
        }
    }
}

impl<K: ObjectKind> Copy for Handle<K> {}

impl<K: ObjectKind> Clone for Handle<K> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<K: ObjectKind> Default for Handle<K> {
    #[inline]
    fn default() -> Self {
        Self::INVALID
    }
}

impl<K: ObjectKind> PartialEq for Handle<K> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.generation == other.generation
    }
}

impl<K: ObjectKind> Eq for Handle<K> {}

impl<K: ObjectKind> PartialOrd for Handle<K> {
    #[inline]
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl<K: ObjectKind> Ord for Handle<K> {
    #[inline]
    fn cmp(&self, other: &Self) -> CmpOrdering {
        self.index
            .cmp(&other.index)
            .then_with(|| self.generation.cmp(&other.generation))
    }
}

impl<K: ObjectKind> Hash for Handle<K> {
    #[inline]
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.to_u64().hash(state);
    }
}

impl<K: ObjectKind> fmt::Debug for Handle<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Handle<{}>({}#{})", K::NAME, self.index, self.generation)
    }
}

impl<K: ObjectKind> sealed::Sealed for Handle<K> {}
impl<K: ObjectKind> DirectMapSafe for Handle<K> {}

impl<K: ObjectKind> Plain for Handle<K> {
    const PLAIN_SIZE: usize = 8;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal = __seal::DirectMapSeal::from_sealed::<Self>();
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn zeroed() -> Self {
        Self::INVALID
    }

    #[inline]
    fn write_plain(&self, dst: &mut [u8]) {
        debug_assert_eq!(dst.len(), 8);
        dst[0..4].copy_from_slice(&self.index.to_le_bytes());
        dst[4..8].copy_from_slice(&self.generation.to_le_bytes());
    }

    #[inline]
    fn read_plain(src: &[u8]) -> Self {
        debug_assert_eq!(src.len(), 8);
        let index = u32::from_le_bytes([src[0], src[1], src[2], src[3]]);
        let generation = u32::from_le_bytes([src[4], src[5], src[6], src[7]]);
        Self::from_raw_parts(index, generation)
    }
}

/// Lock-free atomic 8-byte cell storing a [`Handle<K>`].
///
/// Used inside `atomic` columns and lock-free table-backed containers
/// (directory hash maps, FD tables, RCU hash chains).
#[repr(transparent)]
pub struct AtomicHandle<K: ObjectKind> {
    raw: AtomicU64,
    _kind: PhantomData<fn() -> K>,
}

const _: () = {
    assert!(core::mem::size_of::<AtomicHandle<rvisor_kernel_core::kind::Task>>() == 8);
    assert!(core::mem::align_of::<AtomicHandle<rvisor_kernel_core::kind::Task>>() == 8);
};

impl<K: ObjectKind> AtomicHandle<K> {
    /// Construct an atomic handle cell initialized to `handle`.
    #[inline]
    pub const fn new(handle: Handle<K>) -> Self {
        Self {
            raw: AtomicU64::new(handle.to_u64()),
            _kind: PhantomData,
        }
    }

    /// Construct an atomic handle cell initialized to [`Handle::INVALID`].
    #[inline]
    pub const fn invalid() -> Self {
        Self::new(Handle::INVALID)
    }

    /// Atomically load the stored handle.
    #[inline]
    pub fn load(&self, order: Ordering) -> Handle<K> {
        Handle::from_u64(self.raw.load(order))
    }

    /// Atomically store a handle.
    #[inline]
    pub fn store(&self, handle: Handle<K>, order: Ordering) {
        self.raw.store(handle.to_u64(), order);
    }

    /// Atomically swap the stored handle and return the previous value.
    #[inline]
    pub fn swap(&self, handle: Handle<K>, order: Ordering) -> Handle<K> {
        Handle::from_u64(self.raw.swap(handle.to_u64(), order))
    }

    /// Atomically compare-and-exchange the stored handle.
    #[inline]
    pub fn compare_exchange(
        &self,
        current: Handle<K>,
        new: Handle<K>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Handle<K>, Handle<K>> {
        self.raw
            .compare_exchange(current.to_u64(), new.to_u64(), success, failure)
            .map(Handle::from_u64)
            .map_err(Handle::from_u64)
    }

    /// Weak compare-and-exchange suitable for CAS retry loops.
    #[inline]
    pub fn compare_exchange_weak(
        &self,
        current: Handle<K>,
        new: Handle<K>,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Handle<K>, Handle<K>> {
        self.raw
            .compare_exchange_weak(current.to_u64(), new.to_u64(), success, failure)
            .map(Handle::from_u64)
            .map_err(Handle::from_u64)
    }

    /// Return the underlying raw `AtomicU64` (for packed sentinel protocols).
    #[inline]
    pub fn as_raw(&self) -> &AtomicU64 {
        &self.raw
    }
}

impl<K: ObjectKind> Default for AtomicHandle<K> {
    #[inline]
    fn default() -> Self {
        Self::invalid()
    }
}

impl<K: ObjectKind> fmt::Debug for AtomicHandle<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("AtomicHandle")
            .field(&self.load(Ordering::Relaxed))
            .finish()
    }
}

impl<K: ObjectKind> sealed::Sealed for AtomicHandle<K> {}
impl<K: ObjectKind> DirectMapSafe for AtomicHandle<K> {}

impl<K: ObjectKind> AtomicRow for AtomicHandle<K> {
    const PLAIN_SIZE: usize = 8;
    const __DIRECT_MAP_SEAL: __seal::DirectMapSeal = __seal::DirectMapSeal::from_sealed::<Self>();
    const DIRECT_MAP_COMPATIBLE: bool = Self::__DIRECT_MAP_SEAL.is_enabled();

    #[inline]
    fn new_zeroed() -> Self {
        Self::invalid()
    }

    #[inline]
    fn reset_atomic(&self) {
        self.store(Handle::INVALID, Ordering::Relaxed);
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        self.load(Ordering::Acquire).write_plain(dst);
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        self.store(Handle::read_plain(src), Ordering::Relaxed);
    }
}
