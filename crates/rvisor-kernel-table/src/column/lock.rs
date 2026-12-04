use core::fmt;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_core::{HostError, HostRegion, LockLevel, ObjectKind};

use crate::handle::Handle;
use crate::lock::{
    HeldLockToken, LockAcquirePolicy, LockDomainAccess, LockDomainId, LockOrderError,
    ReadLockToken, RowLock, SnapshotLockAttempt, WriteLockToken, sealed_lock,
    unregister_lock_domain,
};
use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError};
use crate::plain::{CachePadded, Plain};
use crate::quiescence::{QuiescenceDomain, SnapshotEpochPin};
use crate::storage::{ChunkBacking, ChunkedArray, RegionGuard, StagedChunk, StagedRadix};
use crate::table::{ColumnChunkOps, Table, TableId};

use super::guarded::GuardedColumn;

// ===========================================================================
// 3. Per-row LockColumn<K> (dense 4B or CachePadded 64B) — NEVER persisted
// ===========================================================================

pub(super) struct DenseLockStorage {
    pub(super) descriptor: ColumnDescriptor,
    pub(super) domain: LockDomainId,
    pub(super) quiescence: Arc<QuiescenceDomain>,
    pub(super) chunks: ChunkedArray<RowLock>,
}

impl LockDomainAccess for DenseLockStorage {
    #[inline]
    fn pin_quiescence(&self) -> Option<SnapshotEpochPin<'_>> {
        Some(self.quiescence.pin_for_snapshot())
    }

    #[inline]
    fn try_read_row(&self, row_index: u32) -> SnapshotLockAttempt<'_> {
        let Some(ptr) = self.chunks.slot_ptr(row_index) else {
            return SnapshotLockAttempt::NoSlot;
        };
        // SAFETY: Caller pinned `self.quiescence` preventing chunk unmap;
        // every slot in a present `DenseLockStorage` chunk is an initialized `RowLock`.
        match unsafe { (*ptr).try_read_guard() } {
            Some(g) => SnapshotLockAttempt::Locked(g),
            None => SnapshotLockAttempt::Busy,
        }
    }
}

impl Drop for DenseLockStorage {
    fn drop(&mut self) {
        unregister_lock_domain(self.domain);
    }
}

impl ColumnChunkOps for DenseLockStorage {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        // SAFETY: an unlocked `RowLock` is a zero `AtomicU32`.
        unsafe { self.chunks.ensure_zeroed_chunk(chunk_idx) }.map(|_| ())
    }

    fn attach_slab_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<(), HostError> {
        // SAFETY: an unlocked `RowLock` is a zero `AtomicU32`.
        unsafe {
            self.chunks
                .attach_slab_zeroed_chunk(chunk_idx, slab, byte_offset, byte_len)
        }
        .map(|_| ())
    }

    fn is_zero_fill_init(&self) -> bool {
        true
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking> {
        self.chunks.detach_chunk(chunk_idx)
    }

    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize) {
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            // SAFETY: Slot is unshared during allocation after quiescence.
            unsafe {
                (*ptr).reset_unlocked();
            }
        }
    }

    fn allocated_bytes(&self) -> usize {
        self.chunks.allocated_bytes()
    }

    fn dump_chunk_bytes(&self, _chunk_idx: usize, _dst: &mut [u8]) -> Result<(), PersistError> {
        Ok(())
    }

    fn dump_chunk_page_bytes(
        &self,
        _chunk_idx: usize,
        _page_offset: usize,
        _dst: &mut [u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn dirty_pages_in_chunk(&self, _chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        Ok(Vec::new())
    }

    fn stage_zero_chunk(&self, chunk_idx: usize) -> Result<StagedChunk, HostError> {
        self.chunks.stage_chunk_with(chunk_idx, |slot_ptr, _| {
            // SAFETY: Fresh private unshared staged region slot.
            unsafe {
                ptr::write(slot_ptr, RowLock::new());
            }
        })
    }

    fn stage_chunk_from_bytes(
        &self,
        chunk_idx: usize,
        _src: &[u8],
    ) -> Result<StagedChunk, PersistError> {
        Ok(self.stage_zero_chunk(chunk_idx)?)
    }

    unsafe fn stage_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        _source_id: u64,
        _file_offset: u64,
    ) -> Result<StagedChunk, HostError> {
        self.stage_zero_chunk(chunk_idx)
    }

    fn overlay_staged_chunk_page_bytes(
        &self,
        _staged: &mut StagedChunk,
        _page_offset: usize,
        _page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn write_staged_slot_from_plain_bytes(
        &self,
        _staged: &mut StagedChunk,
        _slot_in_chunk: usize,
        _src: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn stage_radix_for_chunks(&self, chunk_indices: &[usize]) -> Result<StagedRadix, HostError> {
        self.chunks.stage_radix_for_chunks(chunk_indices)
    }

    fn commit_staged_chunks(&self, radix: StagedRadix, chunks: Vec<StagedChunk>) {
        self.chunks.commit_staged_chunks(radix, chunks);
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

pub(super) struct PaddedLockStorage {
    pub(super) descriptor: ColumnDescriptor,
    pub(super) domain: LockDomainId,
    pub(super) quiescence: Arc<QuiescenceDomain>,
    pub(super) chunks: ChunkedArray<CachePadded<RowLock>>,
}

impl LockDomainAccess for PaddedLockStorage {
    #[inline]
    fn pin_quiescence(&self) -> Option<SnapshotEpochPin<'_>> {
        Some(self.quiescence.pin_for_snapshot())
    }

    #[inline]
    fn try_read_row(&self, row_index: u32) -> SnapshotLockAttempt<'_> {
        let Some(ptr) = self.chunks.slot_ptr(row_index) else {
            return SnapshotLockAttempt::NoSlot;
        };
        // SAFETY: Caller pinned `self.quiescence` preventing chunk unmap;
        // every slot in a present `PaddedLockStorage` chunk is an initialized
        // `CachePadded<RowLock>`.
        match unsafe { (*ptr).value.try_read_guard() } {
            Some(g) => SnapshotLockAttempt::Locked(g),
            None => SnapshotLockAttempt::Busy,
        }
    }
}

impl Drop for PaddedLockStorage {
    fn drop(&mut self) {
        unregister_lock_domain(self.domain);
    }
}

impl ColumnChunkOps for PaddedLockStorage {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        // SAFETY: an unlocked `RowLock` is a zero `AtomicU32`; padding is free.
        unsafe { self.chunks.ensure_zeroed_chunk(chunk_idx) }.map(|_| ())
    }

    fn attach_slab_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<(), HostError> {
        // SAFETY: an unlocked `RowLock` is a zero `AtomicU32`; padding is free.
        unsafe {
            self.chunks
                .attach_slab_zeroed_chunk(chunk_idx, slab, byte_offset, byte_len)
        }
        .map(|_| ())
    }

    fn is_zero_fill_init(&self) -> bool {
        true
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking> {
        self.chunks.detach_chunk(chunk_idx)
    }

    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize) {
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            // SAFETY: Slot is unshared during allocation after quiescence.
            unsafe {
                (*ptr).value.reset_unlocked();
            }
        }
    }

    fn allocated_bytes(&self) -> usize {
        self.chunks.allocated_bytes()
    }

    fn dump_chunk_bytes(&self, _chunk_idx: usize, _dst: &mut [u8]) -> Result<(), PersistError> {
        Ok(())
    }

    fn dump_chunk_page_bytes(
        &self,
        _chunk_idx: usize,
        _page_offset: usize,
        _dst: &mut [u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn dirty_pages_in_chunk(&self, _chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        Ok(Vec::new())
    }

    fn stage_zero_chunk(&self, chunk_idx: usize) -> Result<StagedChunk, HostError> {
        self.chunks.stage_chunk_with(chunk_idx, |slot_ptr, _| {
            // SAFETY: Fresh private unshared staged region slot.
            unsafe {
                ptr::write(slot_ptr, CachePadded::new(RowLock::new()));
            }
        })
    }

    fn stage_chunk_from_bytes(
        &self,
        chunk_idx: usize,
        _src: &[u8],
    ) -> Result<StagedChunk, PersistError> {
        Ok(self.stage_zero_chunk(chunk_idx)?)
    }

    unsafe fn stage_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        _source_id: u64,
        _file_offset: u64,
    ) -> Result<StagedChunk, HostError> {
        self.stage_zero_chunk(chunk_idx)
    }

    fn overlay_staged_chunk_page_bytes(
        &self,
        _staged: &mut StagedChunk,
        _page_offset: usize,
        _page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn write_staged_slot_from_plain_bytes(
        &self,
        _staged: &mut StagedChunk,
        _slot_in_chunk: usize,
        _src: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn stage_radix_for_chunks(&self, chunk_indices: &[usize]) -> Result<StagedRadix, HostError> {
        self.chunks.stage_radix_for_chunks(chunk_indices)
    }

    fn commit_staged_chunks(&self, radix: StagedRadix, chunks: Vec<StagedChunk>) {
        self.chunks.commit_staged_chunks(radix, chunks);
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

pub(super) enum LockStorageInner {
    Dense(Arc<DenseLockStorage>),
    Padded(Arc<PaddedLockStorage>),
}

impl LockStorageInner {
    #[inline]
    fn descriptor(&self) -> &ColumnDescriptor {
        match self {
            Self::Dense(s) => &s.descriptor,
            Self::Padded(s) => &s.descriptor,
        }
    }

    #[inline]
    fn lock_ptr(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<*const RowLock> {
        match self {
            Self::Dense(s) => s
                .chunks
                .slot_ptr_split(chunk_idx, slot_in_chunk)
                .map(|p| p as *const RowLock),
            Self::Padded(s) => s.chunks.slot_ptr_split(chunk_idx, slot_in_chunk).map(|p| {
                // SAFETY: `value` is the first field of `#[repr(C)] CachePadded<RowLock>`.
                unsafe { ptr::addr_of!((*p).value) }
            }),
        }
    }

    fn allocated_bytes(&self) -> usize {
        match self {
            Self::Dense(s) => s.chunks.allocated_bytes(),
            Self::Padded(s) => s.chunks.allocated_bytes(),
        }
    }

    fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        match self {
            Self::Dense(s) => s.chunks.chunk_region(chunk_idx),
            Self::Padded(s) => s.chunks.chunk_region(chunk_idx),
        }
    }
}

/// Per-row reader-writer lock column at a specific [`LockLevel`].
///
/// Lock columns are never serialized in snapshots; restored tables receive
/// freshly zeroed (unlocked) lock columns.
pub struct LockColumn<K: ObjectKind> {
    pub(super) table_id: TableId,
    pub(super) level: LockLevel,
    pub(super) domain: LockDomainId,
    pub(super) storage: LockStorageInner,
    pub(super) _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind> LockColumn<K> {
    #[inline]
    pub fn table_id(&self) -> TableId {
        self.table_id
    }

    #[inline]
    pub fn level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    pub fn domain(&self) -> LockDomainId {
        self.domain
    }

    /// Acquire a shared read guard on `handle` (returns `None` if `handle` is
    /// stale; panics on [`LockLevel`] order violation).
    pub fn read<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<RowReadGuard<'a, K>> {
        self.try_read_checked(table, handle)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire a shared read guard on `handle`, returning `Err(LockOrderError)`
    /// if acquiring violates [`LockLevel`] ordering.
    pub fn try_read_checked<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Result<Option<RowReadGuard<'a, K>>, LockOrderError> {
        debug_assert_eq!(self.table_id, table.table_id());
        let Some((chunk_idx, slot_in_chunk, hdr_ptr)) = table.verify_handle_live_with_hdr(handle)
        else {
            return Ok(None);
        };
        let token = HeldLockToken::acquire(
            self.level,
            self.domain,
            handle.index,
            LockAcquirePolicy::StrictAscending,
        )?;
        let Some(lock_ptr) = self.storage.lock_ptr(chunk_idx, slot_in_chunk) else {
            return Ok(None);
        };
        // SAFETY: Lock chunk is present and initialized. Re-validate handle
        // liveness immediately after acquiring the lock using `hdr_ptr`.
        unsafe { (*lock_ptr).read_raw() };
        // SAFETY: `hdr_ptr` belongs to the chunk validated above; re-check generation.
        if unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) } != handle.generation {
            // SAFETY: We just acquired read lock on `lock_ptr`.
            unsafe { (*lock_ptr).unlock_read_raw() };
            return Ok(None);
        }
        Ok(Some(RowReadGuard {
            table_id: self.table_id,
            level: self.level,
            domain: self.domain,
            handle,
            chunk_idx,
            slot_in_chunk,
            lock_ptr,
            _token: token,
            _lifetime: PhantomData,
        }))
    }

    /// Acquire an exclusive write guard on `handle` (returns `None` if `handle`
    /// is stale; panics on [`LockLevel`] order violation).
    pub fn write<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<RowWriteGuard<'a, K>> {
        self.try_write_checked(table, handle)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Acquire an exclusive write guard on `handle`, returning
    /// `Err(LockOrderError)` on [`LockLevel`] order violation.
    pub fn try_write_checked<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Result<Option<RowWriteGuard<'a, K>>, LockOrderError> {
        self.try_write_with_policy(table, handle, LockAcquirePolicy::StrictAscending)
    }

    /// Acquire a child dentry row lock while already holding `parent_guard`
    /// (parent-before-child tree ordering on [`LockLevel::DentryRow`]).
    pub fn try_write_child_checked<'a>(
        &'a self,
        table: &'a Table<K>,
        parent_guard: &RowWriteGuard<'_, K>,
        child_handle: Handle<K>,
    ) -> Result<Option<RowWriteGuard<'a, K>>, LockOrderError> {
        debug_assert_eq!(parent_guard.domain, self.domain);
        self.try_write_with_policy(
            table,
            child_handle,
            LockAcquirePolicy::TreeChild {
                parent_key: parent_guard.handle.index,
            },
        )
    }

    /// Acquire two unrelated rows of the same lock column in strictly ascending
    /// index order. For [`LockLevel::DentryRow`], enforces that
    /// [`LockLevel::FsRename`] is currently held.
    pub fn try_write_pair_checked<'a>(
        &'a self,
        table: &'a Table<K>,
        a: Handle<K>,
        b: Handle<K>,
    ) -> Result<Option<RowWriteGuardPair<'a, K>>, LockOrderError> {
        assert_ne!(a.index, b.index, "write_pair requires two distinct rows");
        let (lo, hi) = if a.index < b.index { (a, b) } else { (b, a) };
        let Some(g_lo) = self.try_write_checked(table, lo)? else {
            return Ok(None);
        };
        let Some(g_hi) =
            self.try_write_with_policy(table, hi, LockAcquirePolicy::SameLevelAscendingIndex)?
        else {
            return Ok(None);
        };
        Ok(Some((g_lo, g_hi)))
    }

    fn try_write_with_policy<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
        policy: LockAcquirePolicy,
    ) -> Result<Option<RowWriteGuard<'a, K>>, LockOrderError> {
        debug_assert_eq!(self.table_id, table.table_id());
        let Some((chunk_idx, slot_in_chunk, hdr_ptr)) = table.verify_handle_live_with_hdr(handle)
        else {
            return Ok(None);
        };
        let token = HeldLockToken::acquire(self.level, self.domain, handle.index, policy)?;
        let Some(lock_ptr) = self.storage.lock_ptr(chunk_idx, slot_in_chunk) else {
            return Ok(None);
        };
        // SAFETY: Lock chunk is present and initialized; re-validate liveness
        // after lock acquisition using `hdr_ptr`.
        unsafe { (*lock_ptr).write_raw() };
        // SAFETY: `hdr_ptr` belongs to the chunk validated above; re-check generation.
        if unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) } != handle.generation {
            // SAFETY: We just acquired exclusive write lock on `lock_ptr`.
            unsafe { (*lock_ptr).unlock_write_raw() };
            return Ok(None);
        }
        Ok(Some(RowWriteGuard {
            table_id: self.table_id,
            level: self.level,
            domain: self.domain,
            handle,
            chunk_idx,
            slot_in_chunk,
            lock_ptr,
            token: Some(token),
            _lifetime: PhantomData,
        }))
    }

    /// Persistence descriptor for this lock column (`persisted == false`).
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        self.storage.descriptor()
    }

    /// Total bytes held from [`Host`] by this lock column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunk_region(chunk_idx)
    }
}

/// Pair of exclusive own-row guards acquired in ascending index order.
pub type RowWriteGuardPair<'a, K> = (RowWriteGuard<'a, K>, RowWriteGuard<'a, K>);

/// Shared own-row lock guard (Guard Form 1).
pub struct RowReadGuard<'a, K: ObjectKind> {
    table_id: TableId,
    level: LockLevel,
    domain: LockDomainId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    lock_ptr: *const RowLock,
    _token: HeldLockToken,
    _lifetime: PhantomData<&'a ()>,
}

impl<K: ObjectKind> RowReadGuard<'_, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    #[inline]
    pub fn level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    pub fn domain(&self) -> LockDomainId {
        self.domain
    }

    /// Read a [`GuardedColumn`] protected by this own-row lock.
    #[inline]
    pub fn read<'g, T: Plain>(&'g self, col: &'g GuardedColumn<K, T>) -> &'g T {
        assert_eq!(
            self.table_id, col.table_id,
            "RowReadGuard table mismatch for GuardedColumn"
        );
        assert_eq!(
            self.domain, col.lock_domain,
            "RowReadGuard lock domain mismatch for GuardedColumn"
        );
        let ptr = col
            .storage
            .chunks
            .slot_ptr_split(self.chunk_idx, self.slot_in_chunk)
            .expect("column chunk must be present for locked live row");
        // SAFETY: Shared read lock on this row's lock domain prevents any
        // concurrent writer from forming `&mut T`.
        unsafe { &*(*ptr).get() }
    }
}

impl<K: ObjectKind> sealed_lock::Sealed for RowReadGuard<'_, K> {}

impl<K: ObjectKind> ReadLockToken for RowReadGuard<'_, K> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        Some(self.handle.index)
    }
}

impl<K: ObjectKind> fmt::Debug for RowReadGuard<'_, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowReadGuard")
            .field("level", &self.level)
            .field("handle", &self.handle)
            .finish()
    }
}

impl<K: ObjectKind> Drop for RowReadGuard<'_, K> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: `self.lock_ptr` remains valid for `'a` and we hold its read lock.
        unsafe { (*self.lock_ptr).unlock_read_raw() };
    }
}

/// Exclusive own-row lock guard (Guard Form 1). Supports atomic
/// [`Self::downgrade`] to [`RowReadGuard`], and independent drop order so an
/// outer guard can be released while retaining an inner guard.
pub struct RowWriteGuard<'a, K: ObjectKind> {
    table_id: TableId,
    level: LockLevel,
    domain: LockDomainId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    lock_ptr: *const RowLock,
    token: Option<HeldLockToken>,
    _lifetime: PhantomData<&'a ()>,
}

impl<'a, K: ObjectKind> RowWriteGuard<'a, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    #[inline]
    pub fn level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    pub fn domain(&self) -> LockDomainId {
        self.domain
    }

    /// Read a [`GuardedColumn`] protected by this own-row lock.
    #[inline]
    pub fn read<'g, T: Plain>(&'g self, col: &'g GuardedColumn<K, T>) -> &'g T {
        assert_eq!(self.table_id, col.table_id);
        assert_eq!(self.domain, col.lock_domain);
        let ptr = col
            .storage
            .chunks
            .slot_ptr_split(self.chunk_idx, self.slot_in_chunk)
            .expect("column chunk must be present for locked live row");
        // SAFETY: Exclusive write lock guarantees no other reader or writer.
        unsafe { &*(*ptr).get() }
    }

    /// Mutably borrow a [`GuardedColumn`] protected by this own-row lock.
    #[inline]
    pub fn write<'g, T: Plain>(&'g mut self, col: &'g GuardedColumn<K, T>) -> &'g mut T {
        assert_eq!(self.table_id, col.table_id);
        assert_eq!(self.domain, col.lock_domain);
        let ptr = col
            .storage
            .chunks
            .slot_ptr_split(self.chunk_idx, self.slot_in_chunk)
            .expect("column chunk must be present for locked live row");
        // SAFETY: Exclusive write lock + `&mut self` guarantees unique `&mut T`.
        unsafe { &mut *(*ptr).get() }
    }

    /// Atomically downgrade this exclusive write guard to a shared
    /// [`RowReadGuard`] without releasing the lock or disturbing lock order.
    #[inline]
    pub fn downgrade(mut self) -> RowReadGuard<'a, K> {
        let table_id = self.table_id;
        let level = self.level;
        let domain = self.domain;
        let handle = self.handle;
        let chunk_idx = self.chunk_idx;
        let slot_in_chunk = self.slot_in_chunk;
        let lock_ptr = self.lock_ptr;
        let token = self.token.take().expect("RowWriteGuard already consumed");
        // SAFETY: We hold exclusive write lock on `lock_ptr`.
        unsafe { (*lock_ptr).downgrade_raw() };
        core::mem::forget(self);
        RowReadGuard {
            table_id,
            level,
            domain,
            handle,
            chunk_idx,
            slot_in_chunk,
            lock_ptr,
            _token: token,
            _lifetime: PhantomData,
        }
    }
}

impl<K: ObjectKind> sealed_lock::Sealed for RowWriteGuard<'_, K> {}

impl<K: ObjectKind> ReadLockToken for RowWriteGuard<'_, K> {
    #[inline]
    fn lock_domain(&self) -> LockDomainId {
        self.domain
    }

    #[inline]
    fn lock_level(&self) -> LockLevel {
        self.level
    }

    #[inline]
    fn locked_row_index(&self) -> Option<u32> {
        Some(self.handle.index)
    }
}

impl<K: ObjectKind> WriteLockToken for RowWriteGuard<'_, K> {}

impl<K: ObjectKind> fmt::Debug for RowWriteGuard<'_, K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RowWriteGuard")
            .field("level", &self.level)
            .field("handle", &self.handle)
            .finish()
    }
}

impl<K: ObjectKind> Drop for RowWriteGuard<'_, K> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: We hold exclusive write lock on `self.lock_ptr`.
        unsafe { (*self.lock_ptr).unlock_write_raw() };
    }
}
