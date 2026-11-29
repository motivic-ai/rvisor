//! The four column kinds (`atomic`, `guarded`, `private`, `frozen`), plus
//! per-row [`LockColumn`], container-owned [`ContainerGuardedColumn`], and
//! either-or-both [`DualGuardedColumn`].
//!
//! # Soundness summary
//! - [`AtomicColumn<K, A>`]: exposes only `&A` (never `&mut A`). Every slot in
//!   a published chunk is initialized via `A::new_zeroed()` before publication,
//!   and reuse resets via `A::reset_atomic(&self)`.
//! - [`GuardedColumn<K, T>`]: exposes `&T` / `&mut T` **only** through a
//!   matching lock guard (`RowReadGuard`, `RowWriteGuard`, `Sharded*Guard`, or
//!   `Global*Guard`) whose [`LockDomainId`] equals the column's lock domain.
//! - [`ContainerGuardedColumn<C, K, T>`]: exposes `&T` / `&mut T` **only**
//!   through a guard on container `C`, after checking at run time that the
//!   row's recorded owner in [`OwnerColumn<K, C>`] equals the locked container.
//! - [`DualGuardedColumn<K, T>`]: exposes `&T` under **either** of two lock
//!   domains (`lock_a` or `lock_b`), and `&mut T` **only** when holding **both**
//!   exclusively.
//! - [`PrivateColumn<K, T>`]: mediated by [`OwnershipColumn<K>`] (`Running` /
//!   `Parked` / `Claimed`). The owning task thread accesses `&T` / `&mut T` via
//!   its non-`Sync` [`PrivateOwner<K>`] while `Running` (including across
//!   offline guest execution). Another thread accesses `&T` / `&mut T` only
//!   after claiming a `Parked` task (`Parked -> Claimed`).
//! - [`FrozenColumn<K, T>`]: written exclusively via [`DraftSlot`] before
//!   publication (`Release`), then read lock-free via `&T` under an
//!   [`OnlinePin`] until reclaimed after quiescence.

use core::cell::UnsafeCell;
use core::fmt;
use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::{HostError, HostRegion, LockLevel, ObjectKind};

use crate::handle::{AtomicHandle, Handle};
use crate::lock::{
    HeldLockToken, LockAcquirePolicy, LockDomainId, LockOrderError, OwnerMismatchError,
    ReadLockToken, RowLock, WriteLockToken,
};
use crate::persist::{
    ColumnDescriptor, ColumnKind, ColumnSpec, DirtyPageSlice, PersistError,
    query_region_dirty_pages,
};
use crate::plain::{AtomicRow, CachePadded, Plain};
use crate::quiescence::OnlinePin;
use crate::storage::ChunkedArray;
use crate::table::{ColumnChunkOps, DraftSlot, LiveSlot, Table, TableId};

fn validate_ownership_slice(
    bytes: &[u8],
    byte_offset: usize,
    total_data: usize,
) -> Result<(), PersistError> {
    let valid_end = total_data.saturating_sub(byte_offset).min(bytes.len());
    let words = valid_end / 4;
    for i in 0..words {
        let off = i * 4;
        let v = u32::from_le_bytes([bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]]);
        if v > 3 {
            return Err(PersistError::CorruptImage(
                "invalid OwnershipState value in snapshot",
            ));
        }
    }
    Ok(())
}

// ===========================================================================
// 1. AtomicColumn<K, A>
// ===========================================================================

struct AtomicStorage<A: AtomicRow> {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<A>,
}

impl<A: AtomicRow> AtomicStorage<A> {
    fn dirty_pages_all_chunks(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let mut out = Vec::new();
        for chunk_idx in self.chunks.present_chunk_indices() {
            let mut pages = self.dirty_pages_in_chunk(chunk_idx)?;
            out.append(&mut pages);
        }
        Ok(out)
    }
}

impl<A: AtomicRow> ColumnChunkOps for AtomicStorage<A> {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        self.chunks
            .ensure_chunk_with(chunk_idx, |slot_ptr, _| {
                // SAFETY: Fresh unshared region slot.
                unsafe {
                    ptr::write(slot_ptr, A::new_zeroed());
                }
            })
            .map(|_| ())
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.chunks.detach_chunk(chunk_idx)
    }

    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize) {
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            // SAFETY: Chunk is present and all slots are initialized `A`s.
            // Reset goes strictly through `&A` atomics — never `&mut A`.
            unsafe {
                (*ptr).reset_atomic();
            }
        }
    }

    fn allocated_bytes(&self) -> usize {
        self.chunks.allocated_bytes()
    }

    fn dump_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) {
        dst.fill(0);
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return;
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        let chunk_len = self.chunks.chunk_len();
        for slot in 0..chunk_len {
            let off = slot * stride;
            // SAFETY: Present chunk holds `chunk_len` initialized `A`s;
            // `snapshot_bytes` reads strictly through `&A` atomics.
            unsafe {
                (*base.add(slot)).snapshot_bytes(&mut dst[off..off + plain]);
            }
        }
    }

    fn dump_chunk_page_bytes(&self, chunk_idx: usize, page_offset: usize, dst: &mut [u8]) {
        dst.fill(0);
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return;
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        let chunk_len = self.chunks.chunk_len();
        let total_data = chunk_len * stride;
        if page_offset >= total_data {
            return;
        }
        let page_end = page_offset + dst.len();
        let first_slot = page_offset / stride;
        let last_slot = page_end.div_ceil(stride).min(chunk_len);

        if stride <= dst.len()
            && page_offset.is_multiple_of(stride)
            && dst.len().is_multiple_of(stride)
        {
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                // SAFETY: Complete slot inside `[page_offset..page_end)`; read
                // strictly via `&A` atomics.
                unsafe {
                    (*base.add(slot)).snapshot_bytes(&mut dst[rel..rel + plain]);
                }
            }
        } else {
            let mut slot_buf = vec![0u8; stride];
            for slot in first_slot..last_slot {
                slot_buf.fill(0);
                // SAFETY: Present chunk holds initialized `A`s; atomic `&A` read.
                unsafe {
                    (*base.add(slot)).snapshot_bytes(&mut slot_buf[..plain]);
                }
                let s_start = slot * stride;
                let s_end = s_start + stride;
                let ov_start = s_start.max(page_offset);
                let ov_end = s_end.min(page_end);
                dst[ov_start - page_offset..ov_end - page_offset]
                    .copy_from_slice(&slot_buf[ov_start - s_start..ov_end - s_start]);
            }
        }
    }

    fn dirty_pages_in_chunk(&self, chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let Some(region) = self.chunks.chunk_region(chunk_idx) else {
            return Ok(Vec::new());
        };
        query_region_dirty_pages(region, chunk_idx, |page_off, dst| {
            self.dump_chunk_page_bytes(chunk_idx, page_off, dst);
        })
    }

    fn restore_chunk_from_bytes(&self, chunk_idx: usize, src: &[u8]) -> Result<(), PersistError> {
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        let chunk_len = self.chunks.chunk_len();
        let required = chunk_len
            .checked_mul(stride)
            .ok_or(PersistError::CorruptImage("atomic chunk byte overflow"))?;
        if src.len() < required {
            return Err(PersistError::CorruptImage(
                "atomic column chunk shorter than expected",
            ));
        }
        if self.descriptor.kind == ColumnKind::Ownership {
            validate_ownership_slice(src, 0, required)?;
        }
        self.chunks.ensure_chunk_with(chunk_idx, |slot_ptr, slot| {
            // SAFETY: Fresh unshared region slot.
            unsafe {
                ptr::write(slot_ptr, A::new_zeroed());
                if stride > 0 && plain > 0 {
                    let off = slot * stride;
                    (*slot_ptr).restore_bytes(&src[off..off + plain]);
                }
            }
        })?;
        Ok(())
    }

    unsafe fn attach_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        file_offset: u64,
    ) -> Result<(), HostError> {
        // SAFETY: Caller guarantees valid mapped bytes for `[A; chunk_len]`.
        unsafe {
            self.chunks
                .attach_readonly_private_chunk(chunk_idx, source_id, file_offset)
                .map(|_| ())
        }
    }

    fn overlay_chunk_page_bytes(
        &self,
        chunk_idx: usize,
        page_offset: usize,
        page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        let Some(region) = self.chunks.chunk_region(chunk_idx) else {
            return Err(PersistError::CorruptImage(
                "atomic overlay target chunk is not present",
            ));
        };
        let page_end = page_offset
            .checked_add(page_bytes.len())
            .ok_or(PersistError::CorruptImage("atomic overlay offset overflow"))?;
        if page_end > region.len {
            return Err(PersistError::CorruptImage(
                "atomic overlay page exceeds chunk region length",
            ));
        }
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        let chunk_len = self.chunks.chunk_len();
        let total_data = chunk_len * stride;
        if page_offset >= total_data {
            return Ok(());
        }
        if self.descriptor.kind == ColumnKind::Ownership {
            validate_ownership_slice(page_bytes, page_offset, total_data)?;
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        debug_assert!(!base.is_null());
        let first_slot = page_offset / stride;
        let last_slot = page_end.div_ceil(stride).min(chunk_len);

        if stride <= page_bytes.len()
            && page_offset.is_multiple_of(stride)
            && page_bytes.len().is_multiple_of(stride)
        {
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                // SAFETY: Complete slot inside `[page_offset..page_end)`;
                // restored through `&A` atomics during exclusive restore.
                unsafe {
                    (*base.add(slot)).restore_bytes(&page_bytes[rel..rel + plain]);
                }
            }
        } else if A::DIRECT_MAP_COMPATIBLE {
            // Write strictly within `[page_offset..page_end)` so adjacent clean
            // `MAP_PRIVATE` pages are never dirtied on straddling slots.
            // SAFETY: Exclusive pre-publication restore; bounds checked above.
            unsafe {
                let dst = (region.base as *mut u8).add(page_offset);
                ptr::copy_nonoverlapping(page_bytes.as_ptr(), dst, page_bytes.len());
            }
        } else {
            let mut slot_buf = vec![0u8; stride];
            for slot in first_slot..last_slot {
                let s_start = slot * stride;
                let s_end = s_start + stride;
                let ov_start = s_start.max(page_offset);
                let ov_end = s_end.min(page_end);
                slot_buf.fill(0);
                if ov_start > s_start || ov_end < s_end {
                    // SAFETY: Present chunk slot; read existing halves via atomics.
                    unsafe {
                        (*base.add(slot)).snapshot_bytes(&mut slot_buf[..plain]);
                    }
                }
                slot_buf[ov_start - s_start..ov_end - s_start]
                    .copy_from_slice(&page_bytes[ov_start - page_offset..ov_end - page_offset]);
                // SAFETY: Present chunk slot; write merged slot via atomics.
                unsafe {
                    (*base.add(slot)).restore_bytes(&slot_buf[..plain]);
                }
            }
        }
        Ok(())
    }

    fn restore_slot_from_plain_bytes(
        &self,
        chunk_idx: usize,
        slot_in_chunk: usize,
        src: &[u8],
    ) -> Result<(), PersistError> {
        if src.len() != A::PLAIN_SIZE {
            return Err(PersistError::CorruptImage(
                "upgraded atomic slot byte width mismatch",
            ));
        }
        if self.descriptor.kind == ColumnKind::Ownership {
            validate_ownership_slice(src, 0, 4)?;
        }
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            // SAFETY: Present chunk slot; restored through `&A` atomics.
            unsafe {
                (*ptr).restore_bytes(src);
            }
        }
        Ok(())
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

/// Lock-free atomic-only column (`atomic` kind).
///
/// Readers and writers both access `&A` through atomic operations; `&mut A` is
/// never formed. Multi-word updates should hold a row lock and bracket relaxed
/// atomic updates with [`SeqLock`](crate::SeqLock).
pub struct AtomicColumn<K: ObjectKind, A: AtomicRow> {
    table_id: TableId,
    storage: Arc<AtomicStorage<A>>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, A: AtomicRow> AtomicColumn<K, A> {
    /// Lock-free read/atomic access to row `handle` under an [`OnlinePin`].
    #[inline]
    pub fn get<'a>(
        &'a self,
        pin: &'a OnlinePin<'_>,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a A> {
        debug_assert_eq!(self.table_id, table.table_id());
        let slot = table.resolve(pin, handle)?;
        Some(self.get_slot(slot))
    }

    /// Lock-free read/atomic access using an already-resolved [`LiveSlot`].
    #[inline]
    pub fn get_slot<'a>(&'a self, slot: LiveSlot<'a, K>) -> &'a A {
        debug_assert_eq!(self.table_id, slot.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(slot.chunk_idx, slot.slot_in_chunk)
            .expect("column chunk must be present for live slot");
        // SAFETY: Chunk was initialized with `A::new_zeroed()` before Release
        // publication and `slot` borrows from an `OnlinePin` preventing unmap.
        unsafe { &*ptr }
    }

    /// Lock-free read/atomic access by raw `row_index` under an [`OnlinePin`]
    /// without requiring the row's header generation to still be odd.
    ///
    /// Used by RCU lock-free hash chains so a concurrent reader can still read
    /// `next` from a node that was just unlinked and freed within the current
    /// epoch (the slot cannot be reused or unmapped while `pin` is alive).
    #[inline]
    pub fn get_pinned_by_index<'a>(
        &'a self,
        _pin: &'a OnlinePin<'_>,
        row_index: u32,
    ) -> Option<&'a A> {
        let ptr = self.storage.chunks.slot_ptr(row_index)?;
        // SAFETY: Chunk was initialized with `A::new_zeroed()` before Release
        // publication and `_pin` guarantees the chunk cannot be unmapped while
        // the returned reference is alive.
        Some(unsafe { &*ptr })
    }

    /// Initialize an unpublished [`DraftSlot`]'s atomic fields through `&A`.
    #[inline]
    pub fn init(&self, draft: &DraftSlot<'_, K>, f: impl FnOnce(&A)) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Chunk is initialized and present; access is strictly `&A`.
        f(unsafe { &*ptr });
    }

    /// Access `&A` while holding any valid row/global guard over a live handle.
    #[inline]
    pub fn get_guarded<'a>(&'a self, table: &'a Table<K>, handle: Handle<K>) -> Option<&'a A> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Present chunk holds initialized `A`s.
        Some(unsafe { &*ptr })
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes currently held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 2. Plain cell storage shared by Guarded, ContainerGuarded, DualGuarded,
//    Private, and Frozen columns
// ===========================================================================

struct PlainStorage<T: Plain> {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<UnsafeCell<T>>,
}

// SAFETY: Access to `UnsafeCell<T>` inside `PlainStorage` is mediated by
// column-specific synchronization (locks, ownership words, or frozen
// publication + quiescence).
unsafe impl<T: Plain + Send> Send for PlainStorage<T> {}
unsafe impl<T: Plain + Sync> Sync for PlainStorage<T> {}

impl<T: Plain> PlainStorage<T> {
    fn dirty_pages_all_chunks(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let mut out = Vec::new();
        for chunk_idx in self.chunks.present_chunk_indices() {
            let mut pages = self.dirty_pages_in_chunk(chunk_idx)?;
            out.append(&mut pages);
        }
        Ok(out)
    }
}

impl<T: Plain> ColumnChunkOps for PlainStorage<T> {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        self.chunks
            .ensure_chunk_with(chunk_idx, |slot_ptr, _| {
                // SAFETY: Fresh unshared region slot.
                unsafe {
                    ptr::write(slot_ptr, UnsafeCell::new(T::zeroed()));
                }
            })
            .map(|_| ())
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.chunks.detach_chunk(chunk_idx)
    }

    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize) {
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            // SAFETY: Called only during `Table::alloc_draft` when the slot is
            // exclusively owned (header even, past quiescence).
            unsafe {
                ptr::write((*ptr).get(), T::zeroed());
            }
        }
    }

    fn allocated_bytes(&self) -> usize {
        self.chunks.allocated_bytes()
    }

    fn dump_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) {
        dst.fill(0);
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return;
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        let chunk_len = self.chunks.chunk_len();
        for slot in 0..chunk_len {
            let off = slot * stride;
            // SAFETY: Snapshot safe point (stop-the-world); no concurrent
            // writer holds a mutable borrow on this column.
            unsafe {
                (*(*base.add(slot)).get()).write_plain(&mut dst[off..off + plain]);
            }
        }
    }

    fn dump_chunk_page_bytes(&self, chunk_idx: usize, page_offset: usize, dst: &mut [u8]) {
        dst.fill(0);
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return;
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        let chunk_len = self.chunks.chunk_len();
        let total_data = chunk_len * stride;
        if page_offset >= total_data {
            return;
        }
        let page_end = page_offset + dst.len();
        let first_slot = page_offset / stride;
        let last_slot = page_end.div_ceil(stride).min(chunk_len);

        if stride <= dst.len()
            && page_offset.is_multiple_of(stride)
            && dst.len().is_multiple_of(stride)
        {
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                // SAFETY: Snapshot safe point; complete slot inside page.
                unsafe {
                    (*(*base.add(slot)).get()).write_plain(&mut dst[rel..rel + plain]);
                }
            }
        } else {
            let mut slot_buf = vec![0u8; stride];
            for slot in first_slot..last_slot {
                slot_buf.fill(0);
                // SAFETY: Snapshot safe point; read slot cleanly via `write_plain`.
                unsafe {
                    (*(*base.add(slot)).get()).write_plain(&mut slot_buf[..plain]);
                }
                let s_start = slot * stride;
                let s_end = s_start + stride;
                let ov_start = s_start.max(page_offset);
                let ov_end = s_end.min(page_end);
                dst[ov_start - page_offset..ov_end - page_offset]
                    .copy_from_slice(&slot_buf[ov_start - s_start..ov_end - s_start]);
            }
        }
    }

    fn dirty_pages_in_chunk(&self, chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let Some(region) = self.chunks.chunk_region(chunk_idx) else {
            return Ok(Vec::new());
        };
        query_region_dirty_pages(region, chunk_idx, |page_off, dst| {
            self.dump_chunk_page_bytes(chunk_idx, page_off, dst);
        })
    }

    fn restore_chunk_from_bytes(&self, chunk_idx: usize, src: &[u8]) -> Result<(), PersistError> {
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        let chunk_len = self.chunks.chunk_len();
        let required = chunk_len
            .checked_mul(stride)
            .ok_or(PersistError::CorruptImage("plain chunk byte overflow"))?;
        if src.len() < required {
            return Err(PersistError::CorruptImage(
                "plain column chunk shorter than expected",
            ));
        }
        self.chunks.ensure_chunk_with(chunk_idx, |slot_ptr, slot| {
            let val = if stride > 0 && plain > 0 {
                let off = slot * stride;
                T::read_plain(&src[off..off + plain])
            } else {
                T::zeroed()
            };
            // SAFETY: Fresh unshared region slot.
            unsafe {
                ptr::write(slot_ptr, UnsafeCell::new(val));
            }
        })?;
        Ok(())
    }

    unsafe fn attach_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        file_offset: u64,
    ) -> Result<(), HostError> {
        // SAFETY: Caller guarantees valid mapped bytes for `[UnsafeCell<T>; chunk_len]`.
        unsafe {
            self.chunks
                .attach_readonly_private_chunk(chunk_idx, source_id, file_offset)
                .map(|_| ())
        }
    }

    fn overlay_chunk_page_bytes(
        &self,
        chunk_idx: usize,
        page_offset: usize,
        page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        let Some(region) = self.chunks.chunk_region(chunk_idx) else {
            return Err(PersistError::CorruptImage(
                "plain overlay target chunk is not present",
            ));
        };
        let page_end = page_offset
            .checked_add(page_bytes.len())
            .ok_or(PersistError::CorruptImage("plain overlay offset overflow"))?;
        if page_end > region.len {
            return Err(PersistError::CorruptImage(
                "plain overlay page exceeds chunk region length",
            ));
        }
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        let chunk_len = self.chunks.chunk_len();
        let total_data = chunk_len * stride;
        if page_offset >= total_data {
            return Ok(());
        }
        let base = self.chunks.chunk_ptr(chunk_idx);
        debug_assert!(!base.is_null());
        let first_slot = page_offset / stride;
        let last_slot = page_end.div_ceil(stride).min(chunk_len);

        if stride <= page_bytes.len()
            && page_offset.is_multiple_of(stride)
            && page_bytes.len().is_multiple_of(stride)
        {
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                let val = T::read_plain(&page_bytes[rel..rel + plain]);
                // SAFETY: Exclusive pre-publication restore; complete slot in page.
                unsafe {
                    ptr::write((*base.add(slot)).get(), val);
                }
            }
        } else if T::DIRECT_MAP_COMPATIBLE {
            // Write strictly within `[page_offset..page_end)` so adjacent clean
            // `MAP_PRIVATE` pages are never dirtied on straddling slots.
            // SAFETY: Exclusive pre-publication restore; bounds checked above.
            unsafe {
                let dst = (region.base as *mut u8).add(page_offset);
                ptr::copy_nonoverlapping(page_bytes.as_ptr(), dst, page_bytes.len());
            }
        } else {
            let mut slot_buf = vec![0u8; stride];
            for slot in first_slot..last_slot {
                let s_start = slot * stride;
                let s_end = s_start + stride;
                let ov_start = s_start.max(page_offset);
                let ov_end = s_end.min(page_end);
                slot_buf.fill(0);
                if ov_start > s_start || ov_end < s_end {
                    // SAFETY: Exclusive pre-publication restore.
                    unsafe {
                        (*(*base.add(slot)).get()).write_plain(&mut slot_buf[..plain]);
                    }
                }
                slot_buf[ov_start - s_start..ov_end - s_start]
                    .copy_from_slice(&page_bytes[ov_start - page_offset..ov_end - page_offset]);
                let val = T::read_plain(&slot_buf[..plain]);
                // SAFETY: Exclusive pre-publication restore.
                unsafe {
                    ptr::write((*base.add(slot)).get(), val);
                }
            }
        }
        Ok(())
    }

    fn restore_slot_from_plain_bytes(
        &self,
        chunk_idx: usize,
        slot_in_chunk: usize,
        src: &[u8],
    ) -> Result<(), PersistError> {
        if src.len() != T::PLAIN_SIZE {
            return Err(PersistError::CorruptImage(
                "upgraded plain slot byte width mismatch",
            ));
        }
        if let Some(ptr) = self.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) {
            let val = T::read_plain(src);
            // SAFETY: Exclusive pre-publication restore.
            unsafe {
                ptr::write((*ptr).get(), val);
            }
        }
        Ok(())
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

// ===========================================================================
// 3. Per-row LockColumn<K> (dense 4B or CachePadded 64B) — NEVER persisted
// ===========================================================================

struct DenseLockStorage {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<RowLock>,
}

impl ColumnChunkOps for DenseLockStorage {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        self.chunks
            .ensure_chunk_with(chunk_idx, |slot_ptr, _| {
                // SAFETY: Fresh unshared region slot.
                unsafe {
                    ptr::write(slot_ptr, RowLock::new());
                }
            })
            .map(|_| ())
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<HostRegion> {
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

    fn dump_chunk_bytes(&self, _chunk_idx: usize, _dst: &mut [u8]) {}

    fn dump_chunk_page_bytes(&self, _chunk_idx: usize, _page_offset: usize, _dst: &mut [u8]) {}

    fn dirty_pages_in_chunk(&self, _chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        Ok(Vec::new())
    }

    fn restore_chunk_from_bytes(&self, chunk_idx: usize, _src: &[u8]) -> Result<(), PersistError> {
        self.ensure_chunk(chunk_idx)?;
        Ok(())
    }

    unsafe fn attach_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        _source_id: u64,
        _file_offset: u64,
    ) -> Result<(), HostError> {
        self.ensure_chunk(chunk_idx)
    }

    fn overlay_chunk_page_bytes(
        &self,
        _chunk_idx: usize,
        _page_offset: usize,
        _page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn restore_slot_from_plain_bytes(
        &self,
        _chunk_idx: usize,
        _slot_in_chunk: usize,
        _src: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

struct PaddedLockStorage {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<CachePadded<RowLock>>,
}

impl ColumnChunkOps for PaddedLockStorage {
    fn descriptor(&self) -> &ColumnDescriptor {
        &self.descriptor
    }

    fn chunk_byte_len(&self) -> usize {
        self.chunks.chunk_byte_len()
    }

    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError> {
        self.chunks
            .ensure_chunk_with(chunk_idx, |slot_ptr, _| {
                // SAFETY: Fresh unshared region slot.
                unsafe {
                    ptr::write(slot_ptr, CachePadded::new(RowLock::new()));
                }
            })
            .map(|_| ())
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<HostRegion> {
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

    fn dump_chunk_bytes(&self, _chunk_idx: usize, _dst: &mut [u8]) {}

    fn dump_chunk_page_bytes(&self, _chunk_idx: usize, _page_offset: usize, _dst: &mut [u8]) {}

    fn dirty_pages_in_chunk(&self, _chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        Ok(Vec::new())
    }

    fn restore_chunk_from_bytes(&self, chunk_idx: usize, _src: &[u8]) -> Result<(), PersistError> {
        self.ensure_chunk(chunk_idx)?;
        Ok(())
    }

    unsafe fn attach_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        _source_id: u64,
        _file_offset: u64,
    ) -> Result<(), HostError> {
        self.ensure_chunk(chunk_idx)
    }

    fn overlay_chunk_page_bytes(
        &self,
        _chunk_idx: usize,
        _page_offset: usize,
        _page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn restore_slot_from_plain_bytes(
        &self,
        _chunk_idx: usize,
        _slot_in_chunk: usize,
        _src: &[u8],
    ) -> Result<(), PersistError> {
        Ok(())
    }

    fn clear_all_chunks_for_rollback(&self) {
        self.chunks.clear_all_chunks_for_rollback();
    }
}

enum LockStorageInner {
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
    table_id: TableId,
    level: LockLevel,
    domain: LockDomainId,
    storage: LockStorageInner,
    _kind: PhantomData<fn() -> K>,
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

// ===========================================================================
// 4. GuardedColumn<K, T> (Guard Form 1 — own-row, sharded, or global lock)
// ===========================================================================

/// Plain-data column readable and writable **only** through its protecting lock
/// guard (`guarded` kind).
pub struct GuardedColumn<K: ObjectKind, T: Plain> {
    table_id: TableId,
    lock_domain: LockDomainId,
    storage: Arc<PlainStorage<T>>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> GuardedColumn<K, T> {
    #[inline]
    pub fn lock_domain(&self) -> LockDomainId {
        self.lock_domain
    }

    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: `draft` has exclusive unpublished access to this slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Read a row through any matching [`ReadLockToken`] (supports
    /// `GlobalReadGuard`, `GlobalWriteGuard`, `Sharded*Guard`, `Row*Guard`).
    #[inline]
    pub fn read_with<'a, G: ReadLockToken>(
        &'a self,
        guard: &'a G,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a T> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            guard.lock_domain(),
            self.lock_domain,
            "lock guard domain mismatch for GuardedColumn"
        );
        verify_guard_covers_row(guard, handle.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: `guard` holds at least a shared lock covering `handle.index`.
        Some(unsafe { &*(*ptr).get() })
    }

    /// Mutably access a row through any matching exclusive [`WriteLockToken`].
    #[inline]
    pub fn write_with<'a, G: WriteLockToken>(
        &'a self,
        guard: &'a mut G,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a mut T> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            guard.lock_domain(),
            self.lock_domain,
            "lock guard domain mismatch for GuardedColumn"
        );
        verify_guard_covers_row(guard, handle.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: `guard` holds an exclusive lock covering `handle.index`, and
        // `&mut G` ensures unique mutable borrow of this guard.
        Some(unsafe { &mut *(*ptr).get() })
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes currently held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

#[inline]
fn verify_guard_covers_row<G: ReadLockToken>(guard: &G, row_index: u32) {
    if let Some(locked_idx) = guard.locked_row_index() {
        assert_eq!(
            locked_idx, row_index,
            "per-row guard locks row {locked_idx}, cannot access row {row_index}"
        );
    } else if let Some((shard, mask)) = guard.locked_shard() {
        let h = row_index.wrapping_mul(0x9E37_79B1);
        let expected = ((h >> 16) as usize ^ (h as usize)) & mask;
        assert_eq!(
            shard, expected,
            "sharded guard locks shard {shard}, cannot access row {row_index} (shard {expected})"
        );
    }
}

// ===========================================================================
// 5. Container-owned guard (Guard Form 2)
// ===========================================================================

/// Atomic owner column recording which container row `Handle<C>` currently
/// owns each row in `Table<K>` (e.g., which `WaitQueue` owns a `WaitEntry`).
pub struct OwnerColumn<K: ObjectKind, C: ObjectKind> {
    table_id: TableId,
    container_lock_domain: LockDomainId,
    owners: AtomicColumn<K, AtomicHandle<C>>,
}

impl<K: ObjectKind, C: ObjectKind> OwnerColumn<K, C> {
    /// Read the currently recorded container owner of `row` (for diagnostics /
    /// lock-free inspection).
    #[inline]
    pub fn owner_of(&self, table: &Table<K>, row: Handle<K>) -> Option<Handle<C>> {
        self.owners
            .get_guarded(table, row)
            .map(|a| a.load(Ordering::Acquire))
    }

    /// Claim ownership of an unattached `row` (`INVALID -> container`) while
    /// holding the container's exclusive lock guard.
    ///
    /// Returns `Ok(())` on success, or `Err(OwnerMismatchError)` if `row` is
    /// already owned by another container.
    pub fn attach(
        &self,
        container_guard: &mut RowWriteGuard<'_, C>,
        table: &Table<K>,
        row: Handle<K>,
    ) -> Result<(), OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            container_guard.domain(),
            self.container_lock_domain,
            "container guard domain mismatch on OwnerColumn::attach"
        );
        let cell = self
            .owners
            .get_guarded(table, row)
            .expect("OwnerColumn::attach called on stale row handle");
        match cell.compare_exchange(
            Handle::INVALID,
            container_guard.handle(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(existing) => Err(OwnerMismatchError {
                locked_container: container_guard.handle(),
                recorded_owner: existing,
            }),
        }
    }

    /// Release ownership of `row` (`container -> INVALID`) while holding the
    /// container's exclusive lock guard.
    pub fn detach(
        &self,
        container_guard: &mut RowWriteGuard<'_, C>,
        table: &Table<K>,
        row: Handle<K>,
    ) -> Result<(), OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(
            container_guard.domain(),
            self.container_lock_domain,
            "container guard domain mismatch on OwnerColumn::detach"
        );
        let cell = self
            .owners
            .get_guarded(table, row)
            .expect("OwnerColumn::detach called on stale row handle");
        match cell.compare_exchange(
            container_guard.handle(),
            Handle::INVALID,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => Ok(()),
            Err(actual) => Err(OwnerMismatchError {
                locked_container: container_guard.handle(),
                recorded_owner: actual,
            }),
        }
    }

    #[inline]
    fn check_owner(
        &self,
        table: &Table<K>,
        row: Handle<K>,
        locked_container: Handle<C>,
    ) -> Result<(), OwnerMismatchError<C>> {
        let recorded = self
            .owner_of(table, row)
            .expect("container-guarded access on stale row handle");
        if recorded == locked_container {
            Ok(())
        } else {
            Err(OwnerMismatchError {
                locked_container,
                recorded_owner: recorded,
            })
        }
    }

    /// Persistence descriptor for this owner column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        self.owners.descriptor()
    }

    /// Total bytes currently held from [`Host`] by this owner column.
    pub fn allocated_bytes(&self) -> usize {
        self.owners.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.owners.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this owner column
    /// via `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.owners.dirty_pages_for_snapshot()
    }
}

/// Column on `Table<K>` whose fields are guarded by whichever container row `C`
/// currently owns the row (Guard Form 2, e.g. wait-entry list links guarded by
/// their wait queue's lock).
///
/// Every access checks at run time that `owner_col[row] == locked_container`.
pub struct ContainerGuardedColumn<C: ObjectKind, K: ObjectKind, T: Plain> {
    table_id: TableId,
    container_lock_domain: LockDomainId,
    storage: Arc<PlainStorage<T>>,
    _markers: PhantomData<fn() -> (C, K)>,
}

impl<C: ObjectKind, K: ObjectKind, T: Plain> ContainerGuardedColumn<C, K, T> {
    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive access to unpublished draft slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Checked shared read of `row` under a container read guard, returning
    /// `Err(OwnerMismatchError)` if `row`'s recorded owner does not equal
    /// `container_guard.handle()`.
    pub fn try_read<'a>(
        &'a self,
        container_guard: &'a RowReadGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: `row` is owned by `container_guard.handle()` (which cannot
        // detach without exclusive container lock), and we hold its read lock.
        Ok(unsafe { &*(*ptr).get() })
    }

    /// Shared read of `row` under a container read guard (panics on owner
    /// mismatch).
    pub fn read<'a>(
        &'a self,
        container_guard: &'a RowReadGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> &'a T {
        self.try_read(container_guard, owner_col, table, row)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Checked shared read of `row` under a container write guard.
    pub fn try_read_from_write<'a>(
        &'a self,
        container_guard: &'a RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: Exclusive container lock + verified ownership.
        Ok(unsafe { &*(*ptr).get() })
    }

    /// Checked exclusive write access to `row` under a container write guard,
    /// returning `Err(OwnerMismatchError)` on mismatched owner.
    pub fn try_write<'a>(
        &'a self,
        container_guard: &'a mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Result<&'a mut T, OwnerMismatchError<C>> {
        assert_eq!(self.table_id, table.table_id());
        assert_eq!(container_guard.domain(), self.container_lock_domain);
        owner_col.check_owner(table, row, container_guard.handle())?;
        let (chunk_idx, slot_in_chunk) = table
            .verify_handle_live(row)
            .expect("verified owner implies live row");
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("column chunk must be present");
        // SAFETY: Row has at most one owner at a time, and we hold exclusive
        // `&mut RowWriteGuard` on that exact owner container.
        Ok(unsafe { &mut *(*ptr).get() })
    }

    /// Exclusive write access to `row` under a container write guard (panics on
    /// mismatched owner).
    pub fn write<'a>(
        &'a self,
        container_guard: &'a mut RowWriteGuard<'_, C>,
        owner_col: &OwnerColumn<K, C>,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> &'a mut T {
        self.try_write(container_guard, owner_col, table, row)
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 6. Either-or-both guard (Guard Form 3 — DualGuardedColumn)
// ===========================================================================

/// Plain-data column readable under **either** of two locks (`lock_a` or
/// `lock_b`), and writable **only** when holding **both** locks exclusively
/// (Guard Form 3, e.g. a thread group's task list).
pub struct DualGuardedColumn<K: ObjectKind, T: Plain> {
    table_id: TableId,
    lock_a: LockDomainId,
    lock_b: LockDomainId,
    storage: Arc<PlainStorage<T>>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> DualGuardedColumn<K, T> {
    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive access to unpublished draft slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Read `row` while holding **either** `lock_a` OR `lock_b` (shared or
    /// exclusive).
    pub fn read_with_either<'a, G: ReadLockToken>(
        &'a self,
        guard: &'a G,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Option<&'a T> {
        assert_eq!(self.table_id, table.table_id());
        let d = guard.lock_domain();
        assert!(
            d == self.lock_a || d == self.lock_b,
            "DualGuardedColumn::read_with_either requires lock domain {:?} or {:?}, got {:?}",
            self.lock_a,
            self.lock_b,
            d
        );
        verify_guard_covers_row(guard, row.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(row)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Writing requires holding BOTH locks exclusively, so holding
        // EITHER lock prevents any concurrent writer.
        Some(unsafe { &*(*ptr).get() })
    }

    /// Mutably access `row` while holding **BOTH** `lock_a` AND `lock_b`
    /// exclusively.
    pub fn write_with_both<'a, GA: WriteLockToken, GB: WriteLockToken>(
        &'a self,
        guard_a: &'a mut GA,
        guard_b: &'a mut GB,
        table: &'a Table<K>,
        row: Handle<K>,
    ) -> Option<&'a mut T> {
        assert_eq!(self.table_id, table.table_id());
        let da = guard_a.lock_domain();
        let db = guard_b.lock_domain();
        assert!(
            (da == self.lock_a && db == self.lock_b) || (da == self.lock_b && db == self.lock_a),
            "DualGuardedColumn::write_with_both requires BOTH lock domains {:?} and {:?}, got ({:?}, {:?})",
            self.lock_a,
            self.lock_b,
            da,
            db
        );
        verify_guard_covers_row(guard_a, row.index);
        verify_guard_covers_row(guard_b, row.index);
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(row)?;
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Both protecting locks are held exclusively (`&mut GA`,
        // `&mut GB`), ruling out all readers (under A or B) and all other writers.
        Some(unsafe { &mut *(*ptr).get() })
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 7. PrivateColumn<K, T> & OwnershipWord (`running` / `parked` / `claimed`)
// ===========================================================================

/// Atomic ownership state protecting a task's `private` columns.
#[repr(u32)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OwnershipState {
    /// Freshly allocated or detached row with no bound owner yet.
    Unbound = 0,
    /// Owned exclusively by the task's thread (including while running guest
    /// code offline for quiescence).
    Running = 1,
    /// Task thread has parked and relinquished private access; available to be
    /// claimed by a tracer, `/proc` reader, or snapshot coordinator.
    Parked = 2,
    /// Temporarily claimed exclusively by another thread while parked.
    Claimed = 3,
}

impl OwnershipState {
    #[inline]
    fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Unbound,
            1 => Self::Running,
            2 => Self::Parked,
            3 => Self::Claimed,
            other => panic!("corrupt OwnershipWord state: {other}"),
        }
    }
}

/// Atomic ownership word mediating `private` column access for one row.
#[repr(C)]
#[derive(Debug, Default)]
pub struct OwnershipWord {
    state: AtomicU32,
}

impl OwnershipWord {
    #[inline]
    pub const fn new_unbound() -> Self {
        Self {
            state: AtomicU32::new(OwnershipState::Unbound as u32),
        }
    }

    #[inline]
    pub const fn new_running() -> Self {
        Self {
            state: AtomicU32::new(OwnershipState::Running as u32),
        }
    }

    #[inline]
    pub fn state(&self) -> OwnershipState {
        OwnershipState::from_u32(self.state.load(Ordering::Acquire))
    }
}

impl AtomicRow for OwnershipWord {
    const PLAIN_SIZE: usize = 4;

    #[inline]
    fn new_zeroed() -> Self {
        Self::new_unbound()
    }

    #[inline]
    fn reset_atomic(&self) {
        self.state
            .store(OwnershipState::Unbound as u32, Ordering::Relaxed);
    }

    #[inline]
    fn snapshot_bytes(&self, dst: &mut [u8]) {
        self.state.load(Ordering::Relaxed).write_plain(dst);
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        let v = u32::read_plain(src);
        let _ = OwnershipState::from_u32(v);
        self.state.store(v, Ordering::Relaxed);
    }
}

/// Per-row [`OwnershipWord`] column mediating access to [`PrivateColumn`]s on
/// `Table<K>`.
pub struct OwnershipColumn<K: ObjectKind> {
    table_id: TableId,
    words: AtomicColumn<K, OwnershipWord>,
}

impl<K: ObjectKind> OwnershipColumn<K> {
    /// Atomically mint the single [`PrivateOwner<K>`] capability for a freshly
    /// published (or unbound) row (`Unbound -> Running`).
    ///
    /// Returns `None` if `handle` is stale or already bound (`Running`,
    /// `Parked`, or `Claimed`), preventing safe code from ever minting two
    /// aliasing [`PrivateOwner<K>`] tokens for the same row.
    pub fn bind_owner(&self, table: &Table<K>, handle: Handle<K>) -> Option<PrivateOwner<K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        word.state
            .compare_exchange(
                OwnershipState::Unbound as u32,
                OwnershipState::Running as u32,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(PrivateOwner {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            _not_sync: PhantomData,
        })
    }

    /// Inspect the current [`OwnershipState`] of `handle`.
    pub fn state_of(&self, table: &Table<K>, handle: Handle<K>) -> Option<OwnershipState> {
        self.words
            .get_guarded(table, handle)
            .map(OwnershipWord::state)
    }

    /// Attempt to claim a `Parked` row (`Parked -> Claimed`) from another
    /// thread (tracer, `/proc`, snapshot).
    ///
    /// Returns `None` if the row is stale, currently `Running` (including while
    /// executing guest code offline!), or already `Claimed`.
    pub fn try_claim<'a>(
        &'a self,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<ClaimedPrivateGuard<'a, K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        word.state
            .compare_exchange(
                OwnershipState::Parked as u32,
                OwnershipState::Claimed as u32,
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(ClaimedPrivateGuard {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            word,
        })
    }

    /// Atomically claim ownership of a restored `Parked` row (`Parked -> Running`),
    /// minting a fresh [`PrivateOwner<K>`] after snapshot restore.
    ///
    /// Returns `None` if `handle` is stale or not currently `Parked`.
    pub fn resume_restored_parked(
        &self,
        table: &Table<K>,
        handle: Handle<K>,
    ) -> Option<PrivateOwner<K>> {
        debug_assert_eq!(self.table_id, table.table_id());
        let (chunk_idx, slot_in_chunk) = table.verify_handle_live(handle)?;
        let word = self.words.get_guarded(table, handle)?;
        word.state
            .compare_exchange(
                OwnershipState::Parked as u32,
                OwnershipState::Running as u32,
                Ordering::AcqRel,
                Ordering::Relaxed,
            )
            .ok()?;
        Some(PrivateOwner {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            _not_sync: PhantomData,
        })
    }

    /// Persistence descriptor for this ownership column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        self.words.descriptor()
    }

    /// Total bytes held from [`Host`] by this ownership column.
    pub fn allocated_bytes(&self) -> usize {
        self.words.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.words.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this ownership
    /// column via `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.words.dirty_pages_for_snapshot()
    }
}

/// Exclusive capability held by a task's owning thread while in
/// [`OwnershipState::Running`].
///
/// `!Sync` and `!Clone`: cannot be shared across threads. Zero atomic overhead
/// on private-column reads/writes while `Running`. Remains held across
/// quiescence `go_offline()` (guest execution), so guest execution never
/// surrenders private-row ownership.
pub struct PrivateOwner<K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: A task can migrate across host threads only by moving the single
// unique `PrivateOwner` value (never shared via `&PrivateOwner` across threads
// because it is `!Sync`).
unsafe impl<K: ObjectKind> Send for PrivateOwner<K> {}

impl<K: ObjectKind> PrivateOwner<K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    /// Park this task (`Running -> Parked`, `Release`), relinquishing private
    /// column access so tracers / `/proc` / snapshots may claim it.
    pub fn park(self, ownership: &OwnershipColumn<K>, table: &Table<K>) -> ParkedOwner<K> {
        assert_eq!(self.table_id, ownership.table_id);
        let word = ownership
            .words
            .get_guarded(table, self.handle)
            .expect("PrivateOwner::park called on stale row");
        let prev = word
            .state
            .swap(OwnershipState::Parked as u32, Ordering::Release);
        debug_assert_eq!(
            prev,
            OwnershipState::Running as u32,
            "PrivateOwner::park expected Running state"
        );
        ParkedOwner {
            table_id: self.table_id,
            handle: self.handle,
            chunk_idx: self.chunk_idx,
            slot_in_chunk: self.slot_in_chunk,
            _not_sync: PhantomData,
        }
    }

    /// Relinquish exclusive ownership completely (`Running -> Unbound`, `Release`),
    /// allowing the row to be rebound later or cleanly retired.
    pub fn unbind(self, ownership: &OwnershipColumn<K>, table: &Table<K>) {
        assert_eq!(self.table_id, ownership.table_id);
        if let Some(word) = ownership.words.get_guarded(table, self.handle) {
            let prev = word
                .state
                .swap(OwnershipState::Unbound as u32, Ordering::Release);
            debug_assert_eq!(
                prev,
                OwnershipState::Running as u32,
                "PrivateOwner::unbind expected Running state"
            );
        }
    }
}

/// Parked capability held by the owning thread while in
/// [`OwnershipState::Parked`]. Cannot access [`PrivateColumn`]s until resumed.
pub struct ParkedOwner<K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    _not_sync: PhantomData<*mut ()>,
}

// SAFETY: Unique ownership token; `!Sync`.
unsafe impl<K: ObjectKind> Send for ParkedOwner<K> {}

impl<K: ObjectKind> ParkedOwner<K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    /// Try once to win ownership back (`Parked -> Running`, `Acquire`).
    /// Returns `Err(self)` if another thread currently holds a
    /// [`ClaimedPrivateGuard`].
    pub fn try_resume(
        self,
        ownership: &OwnershipColumn<K>,
        table: &Table<K>,
    ) -> Result<PrivateOwner<K>, Self> {
        assert_eq!(self.table_id, ownership.table_id);
        let word = ownership
            .words
            .get_guarded(table, self.handle)
            .expect("ParkedOwner::try_resume called on stale row");
        match word.state.compare_exchange(
            OwnershipState::Parked as u32,
            OwnershipState::Running as u32,
            Ordering::Acquire,
            Ordering::Relaxed,
        ) {
            Ok(_) => Ok(PrivateOwner {
                table_id: self.table_id,
                handle: self.handle,
                chunk_idx: self.chunk_idx,
                slot_in_chunk: self.slot_in_chunk,
                _not_sync: PhantomData,
            }),
            Err(_) => Err(self),
        }
    }

    /// Win ownership back (`Parked -> Running`, `Acquire`), spinning/yielding
    /// until any active [`ClaimedPrivateGuard`] drops.
    pub fn resume(self, ownership: &OwnershipColumn<K>, table: &Table<K>) -> PrivateOwner<K> {
        let mut cur = self;
        let mut spins = 0u32;
        loop {
            match cur.try_resume(ownership, table) {
                Ok(owner) => return owner,
                Err(parked) => {
                    cur = parked;
                    if spins < 32 {
                        spins += 1;
                        core::hint::spin_loop();
                    } else {
                        std::thread::yield_now();
                    }
                }
            }
        }
    }
}

/// Exclusive claim guard held by a non-owner thread (tracer, `/proc`, snapshot)
/// while a task is `Parked -> Claimed`. Automatically restores `Parked`
/// (`Release`) on drop.
pub struct ClaimedPrivateGuard<'a, K: ObjectKind> {
    table_id: TableId,
    handle: Handle<K>,
    chunk_idx: usize,
    slot_in_chunk: usize,
    word: &'a OwnershipWord,
}

impl<K: ObjectKind> ClaimedPrivateGuard<'_, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }
}

impl<K: ObjectKind> Drop for ClaimedPrivateGuard<'_, K> {
    #[inline]
    fn drop(&mut self) {
        let prev = self
            .word
            .state
            .swap(OwnershipState::Parked as u32, Ordering::Release);
        debug_assert_eq!(prev, OwnershipState::Claimed as u32);
    }
}

/// Task-private plain-data column (`private` kind).
///
/// Accessible only via [`PrivateOwner<K>`] (while `Running`) or
/// [`ClaimedPrivateGuard<K>`] (after claiming a `Parked` task).
pub struct PrivateColumn<K: ObjectKind, T: Plain> {
    table_id: TableId,
    storage: Arc<PlainStorage<T>>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> PrivateColumn<K, T> {
    /// Initialize an unpublished [`DraftSlot`] before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive access to unpublished draft slot.
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Read private row data from the owning thread while `Running`.
    #[inline]
    pub fn get<'a>(&'a self, owner: &'a PrivateOwner<K>) -> &'a T {
        assert_eq!(self.table_id, owner.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(owner.chunk_idx, owner.slot_in_chunk)
            .expect("column chunk must be present for live PrivateOwner");
        // SAFETY: While `PrivateOwner` exists, ownership word is `Running` so
        // no other thread can hold a `ClaimedPrivateGuard`.
        unsafe { &*(*ptr).get() }
    }

    /// Mutably access private row data from the owning thread while `Running`.
    #[inline]
    pub fn get_mut<'a>(&'a self, owner: &'a mut PrivateOwner<K>) -> &'a mut T {
        assert_eq!(self.table_id, owner.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(owner.chunk_idx, owner.slot_in_chunk)
            .expect("column chunk must be present for live PrivateOwner");
        // SAFETY: `PrivateOwner` is unique and `!Sync`, ownership word is
        // `Running`, and `&mut PrivateOwner` enforces unique mutable borrow.
        unsafe { &mut *(*ptr).get() }
    }

    /// Read private row data from a non-owner thread holding a
    /// [`ClaimedPrivateGuard`].
    #[inline]
    pub fn get_claimed<'a>(&'a self, claim: &'a ClaimedPrivateGuard<'_, K>) -> &'a T {
        assert_eq!(self.table_id, claim.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(claim.chunk_idx, claim.slot_in_chunk)
            .expect("column chunk must be present for claimed row");
        // SAFETY: Ownership word is `Claimed` (CAS from `Parked`), so owner
        // thread is parked and cannot touch this row until claim drops.
        unsafe { &*(*ptr).get() }
    }

    /// Mutably access private row data from a non-owner thread holding a
    /// [`ClaimedPrivateGuard`].
    #[inline]
    pub fn get_claimed_mut<'a>(&'a self, claim: &'a mut ClaimedPrivateGuard<'_, K>) -> &'a mut T {
        assert_eq!(self.table_id, claim.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(claim.chunk_idx, claim.slot_in_chunk)
            .expect("column chunk must be present for claimed row");
        // SAFETY: Exclusive `Claimed` state + `&mut ClaimedPrivateGuard`.
        unsafe { &mut *(*ptr).get() }
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// 8. FrozenColumn<K, T> (immutable after publish, reclaimed after quiescence)
// ===========================================================================

/// Immutable plain-data column (`frozen` kind).
///
/// Written exclusively via [`Self::init`] on an unpublished [`DraftSlot`],
/// published by [`DraftSlot::publish`] (`Release`), then read lock-free by any
/// thread under an [`OnlinePin`] until the row is freed and reclaimed after
/// quiescence.
pub struct FrozenColumn<K: ObjectKind, T: Plain> {
    table_id: TableId,
    storage: Arc<PlainStorage<T>>,
    _kind: PhantomData<fn() -> K>,
}

impl<K: ObjectKind, T: Plain> FrozenColumn<K, T> {
    /// Exclusively initialize the frozen payload before publication.
    #[inline]
    pub fn init(&self, draft: &mut DraftSlot<'_, K>, value: T) {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: `draft` holds exclusive unpublished ownership (header even);
        // no reader can resolve this slot until `draft.publish()` (`Release`).
        unsafe {
            ptr::write((*ptr).get(), value);
        }
    }

    /// Exclusively mutate the frozen payload before publication.
    #[inline]
    pub fn init_mut<'a>(&'a self, draft: &'a mut DraftSlot<'_, K>) -> &'a mut T {
        debug_assert_eq!(self.table_id, draft.table_id());
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(draft.chunk_idx, draft.slot_in_chunk)
            .expect("column chunk must be present for draft slot");
        // SAFETY: Exclusive unpublished ownership via `&mut DraftSlot`.
        unsafe { &mut *(*ptr).get() }
    }

    /// Lock-free immutable read of a published row under an [`OnlinePin`].
    #[inline]
    pub fn get<'a>(
        &'a self,
        pin: &'a OnlinePin<'_>,
        table: &'a Table<K>,
        handle: Handle<K>,
    ) -> Option<&'a T> {
        debug_assert_eq!(self.table_id, table.table_id());
        let slot = table.resolve(pin, handle)?;
        Some(self.get_slot(slot))
    }

    /// Lock-free immutable read using an already-resolved [`LiveSlot`].
    #[inline]
    pub fn get_slot<'a>(&'a self, slot: LiveSlot<'a, K>) -> &'a T {
        debug_assert_eq!(self.table_id, slot.table_id);
        let ptr = self
            .storage
            .chunks
            .slot_ptr_split(slot.chunk_idx, slot.slot_in_chunk)
            .expect("column chunk must be present for live slot");
        // SAFETY: Row was initialized before `DraftSlot::publish` (`Release`),
        // resolved with `Acquire`, is never mutated while reachable, and `slot`
        // borrows from an `OnlinePin` preventing reuse before quiescence.
        unsafe { &*(*ptr).get() }
    }

    /// Persistence descriptor for this column.
    #[inline]
    pub fn descriptor(&self) -> &ColumnDescriptor {
        &self.storage.descriptor
    }

    /// Total bytes held from [`Host`] by this column.
    pub fn allocated_bytes(&self) -> usize {
        self.storage.chunks.allocated_bytes()
    }

    /// Backing [`HostRegion`] for `chunk_idx`, if present.
    pub fn chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.storage.chunks.chunk_region(chunk_idx)
    }

    /// Query dirty 4 KiB pages across all present chunks of this column via
    /// `host().dirty_pages(...)`.
    pub fn dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        self.storage.dirty_pages_all_chunks()
    }
}

// ===========================================================================
// Table<K> column-factory methods
// ===========================================================================

impl<K: ObjectKind> Table<K> {
    fn add_atomic_column_inner<A: AtomicRow>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
    ) -> Result<AtomicColumn<K, A>, HostError> {
        let shift = self.chunk_shift();
        let (_, storage) = self.register_column_with(
            spec,
            kind,
            A::PLAIN_SIZE,
            core::mem::size_of::<A>(),
            A::DIRECT_MAP_COMPATIBLE,
            |descriptor| {
                Arc::new(AtomicStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                })
            },
        )?;
        Ok(AtomicColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    fn add_plain_storage<T: Plain>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
    ) -> Result<Arc<PlainStorage<T>>, HostError> {
        let shift = self.chunk_shift();
        let (_, storage) = self.register_column_with(
            spec,
            kind,
            T::PLAIN_SIZE,
            core::mem::size_of::<T>(),
            T::DIRECT_MAP_COMPATIBLE,
            |descriptor| {
                Arc::new(PlainStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                })
            },
        )?;
        Ok(storage)
    }

    /// Attach a new lock-free [`AtomicColumn<K, A>`] to this table.
    pub fn add_atomic_column<A: AtomicRow>(&self) -> Result<AtomicColumn<K, A>, HostError> {
        self.add_atomic_column_inner(None, ColumnKind::Atomic)
    }

    /// Attach a named [`AtomicColumn<K, A>`] with explicit schema metadata.
    pub fn add_named_atomic_column<A: AtomicRow>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<AtomicColumn<K, A>, HostError> {
        self.add_atomic_column_inner(Some(spec.into()), ColumnKind::Atomic)
    }

    /// Attach a dense (4 bytes/row) per-row [`LockColumn<K>`] at `level`.
    pub fn add_lock_column(&self, level: LockLevel) -> Result<LockColumn<K>, HostError> {
        self.add_lock_column_inner(None, level)
    }

    /// Attach a named dense (4 bytes/row) per-row [`LockColumn<K>`] at `level`
    /// (`persisted == false`).
    pub fn add_named_lock_column(
        &self,
        spec: impl Into<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        self.add_lock_column_inner(Some(spec.into()), level)
    }

    fn add_lock_column_inner(
        &self,
        spec: Option<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        let shift = self.chunk_shift();
        let (_, storage) = self.register_column_with(
            spec,
            ColumnKind::LockDense,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<RowLock>(),
            false,
            |descriptor| {
                Arc::new(DenseLockStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                })
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain: LockDomainId::next(),
            storage: LockStorageInner::Dense(storage),
            _kind: PhantomData,
        })
    }

    /// Attach a cache-line-padded (64 bytes/row) per-row [`LockColumn<K>`] at
    /// `level` (eliminates false sharing on neighbouring-row lock writes).
    pub fn add_padded_lock_column(&self, level: LockLevel) -> Result<LockColumn<K>, HostError> {
        self.add_padded_lock_column_inner(None, level)
    }

    /// Attach a named cache-line-padded (64 bytes/row) per-row
    /// [`LockColumn<K>`] at `level` (`persisted == false`).
    pub fn add_named_padded_lock_column(
        &self,
        spec: impl Into<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        self.add_padded_lock_column_inner(Some(spec.into()), level)
    }

    fn add_padded_lock_column_inner(
        &self,
        spec: Option<ColumnSpec>,
        level: LockLevel,
    ) -> Result<LockColumn<K>, HostError> {
        let shift = self.chunk_shift();
        let (_, storage) = self.register_column_with(
            spec,
            ColumnKind::LockPadded,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<CachePadded<RowLock>>(),
            false,
            |descriptor| {
                Arc::new(PaddedLockStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                })
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain: LockDomainId::next(),
            storage: LockStorageInner::Padded(storage),
            _kind: PhantomData,
        })
    }

    /// Attach a [`GuardedColumn<K, T>`] protected by lock domain `lock_domain`
    /// (from a `LockColumn::domain()`, `ShardedLock::domain()`, or
    /// `GlobalLock::domain()`).
    pub fn add_guarded_column<T: Plain>(
        &self,
        lock_domain: LockDomainId,
    ) -> Result<GuardedColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(None, ColumnKind::Guarded)?;
        Ok(GuardedColumn {
            table_id: self.table_id(),
            lock_domain,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`GuardedColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_guarded_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        lock_domain: LockDomainId,
    ) -> Result<GuardedColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(Some(spec.into()), ColumnKind::Guarded)?;
        Ok(GuardedColumn {
            table_id: self.table_id(),
            lock_domain,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach an [`OwnerColumn<K, C>`] recording which container row `C` owns
    /// each row of this table (for Guard Form 2).
    pub fn add_owner_column<C: ObjectKind>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        let owners = self.add_atomic_column_inner::<AtomicHandle<C>>(None, ColumnKind::Owner)?;
        Ok(OwnerColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            owners,
        })
    }

    /// Attach a named [`OwnerColumn<K, C>`] with explicit schema metadata.
    pub fn add_named_owner_column<C: ObjectKind>(
        &self,
        spec: impl Into<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        let owners =
            self.add_atomic_column_inner::<AtomicHandle<C>>(Some(spec.into()), ColumnKind::Owner)?;
        Ok(OwnerColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            owners,
        })
    }

    /// Attach a [`ContainerGuardedColumn<C, K, T>`] guarded by the lock of the
    /// container row recorded in `owner_col` (Guard Form 2).
    pub fn add_container_guarded_column<C: ObjectKind, T: Plain>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<ContainerGuardedColumn<C, K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(None, ColumnKind::ContainerGuarded)?;
        Ok(ContainerGuardedColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            storage,
            _markers: PhantomData,
        })
    }

    /// Attach a named [`ContainerGuardedColumn<C, K, T>`] with explicit schema
    /// metadata.
    pub fn add_named_container_guarded_column<C: ObjectKind, T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<ContainerGuardedColumn<C, K, T>, HostError> {
        let storage =
            self.add_plain_storage::<T>(Some(spec.into()), ColumnKind::ContainerGuarded)?;
        Ok(ContainerGuardedColumn {
            table_id: self.table_id(),
            container_lock_domain: container_lock.domain(),
            storage,
            _markers: PhantomData,
        })
    }

    /// Attach a [`DualGuardedColumn<K, T>`] readable under either `lock_a` or
    /// `lock_b`, and writable only under both (Guard Form 3).
    pub fn add_dual_guarded_column<T: Plain>(
        &self,
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    ) -> Result<DualGuardedColumn<K, T>, HostError> {
        assert_ne!(
            lock_a, lock_b,
            "DualGuardedColumn requires two distinct lock domains"
        );
        let storage = self.add_plain_storage::<T>(None, ColumnKind::DualGuarded)?;
        Ok(DualGuardedColumn {
            table_id: self.table_id(),
            lock_a,
            lock_b,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`DualGuardedColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_dual_guarded_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    ) -> Result<DualGuardedColumn<K, T>, HostError> {
        assert_ne!(
            lock_a, lock_b,
            "DualGuardedColumn requires two distinct lock domains"
        );
        let storage = self.add_plain_storage::<T>(Some(spec.into()), ColumnKind::DualGuarded)?;
        Ok(DualGuardedColumn {
            table_id: self.table_id(),
            lock_a,
            lock_b,
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach an [`OwnershipColumn<K>`] (`Running` / `Parked` / `Claimed`) to
    /// mediate [`PrivateColumn`] access for rows of this table.
    pub fn add_ownership_column(&self) -> Result<OwnershipColumn<K>, HostError> {
        let words = self.add_atomic_column_inner::<OwnershipWord>(None, ColumnKind::Ownership)?;
        Ok(OwnershipColumn {
            table_id: self.table_id(),
            words,
        })
    }

    /// Attach a named [`OwnershipColumn<K>`] with explicit schema metadata.
    pub fn add_named_ownership_column(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<OwnershipColumn<K>, HostError> {
        let words = self
            .add_atomic_column_inner::<OwnershipWord>(Some(spec.into()), ColumnKind::Ownership)?;
        Ok(OwnershipColumn {
            table_id: self.table_id(),
            words,
        })
    }

    /// Attach a task-private [`PrivateColumn<K, T>`] to this table.
    pub fn add_private_column<T: Plain>(&self) -> Result<PrivateColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(None, ColumnKind::Private)?;
        Ok(PrivateColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`PrivateColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_private_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<PrivateColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(Some(spec.into()), ColumnKind::Private)?;
        Ok(PrivateColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach an immutable-after-publish [`FrozenColumn<K, T>`] to this table.
    pub fn add_frozen_column<T: Plain>(&self) -> Result<FrozenColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(None, ColumnKind::Frozen)?;
        Ok(FrozenColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach a named [`FrozenColumn<K, T>`] with explicit schema metadata.
    pub fn add_named_frozen_column<T: Plain>(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<FrozenColumn<K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(Some(spec.into()), ColumnKind::Frozen)?;
        Ok(FrozenColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }
}
