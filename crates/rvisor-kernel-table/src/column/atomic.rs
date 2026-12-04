use core::marker::PhantomData;
use core::ptr;
use std::sync::Arc;

use rvisor_kernel_core::{HostError, HostRegion, ObjectKind};

use crate::handle::Handle;
use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError, query_region_dirty_pages};
use crate::plain::{AtomicRow, is_atomic_direct_map_compatible, is_atomic_zero_fill_init};
use crate::quiescence::{OnlinePin, QuiescenceDomain};
use crate::storage::{ChunkBacking, ChunkedArray, RegionGuard, StagedChunk, StagedRadix};
use crate::table::{ColumnChunkOps, DraftSlot, LiveSlot, Table, TableId};

// ===========================================================================
// 1. AtomicColumn<K, A>
// ===========================================================================

pub(super) struct AtomicStorage<A: AtomicRow> {
    pub(super) descriptor: ColumnDescriptor,
    pub(super) chunks: ChunkedArray<A>,
    pub(super) quiescence: Arc<QuiescenceDomain>,
}

impl<A: AtomicRow> AtomicStorage<A> {
    fn dirty_pages_all_chunks(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let _qpin = self.quiescence.pin_for_snapshot();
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
        self.chunks.ensure_atomic_chunk(chunk_idx).map(|_| ())
    }

    fn attach_slab_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<(), HostError> {
        self.chunks
            .attach_slab_atomic_chunk(chunk_idx, slab, byte_offset, byte_len)
            .map(|_| ())
    }

    fn is_zero_fill_init(&self) -> bool {
        is_atomic_zero_fill_init::<A>()
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking> {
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

    fn dump_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) -> Result<(), PersistError> {
        dst.fill(0);
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        let _qpin = self.quiescence.pin_for_snapshot();
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return Ok(());
        }
        let chunk_len = self.chunks.chunk_len();
        for slot in 0..chunk_len {
            let off = slot * stride;
            // SAFETY: `_qpin` prevents chunk unmap; present chunk holds
            // `chunk_len` initialized `A`s; `snapshot_bytes` reads strictly
            // through `&A` atomics (`Ordering::Acquire`).
            unsafe {
                (*base.add(slot)).snapshot_bytes(&mut dst[off..off + plain]);
            }
        }
        Ok(())
    }

    fn dump_chunk_page_bytes(
        &self,
        chunk_idx: usize,
        page_offset: usize,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        dst.fill(0);
        let stride = core::mem::size_of::<A>();
        let plain = A::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        let _qpin = self.quiescence.pin_for_snapshot();
        let base = self.chunks.chunk_ptr(chunk_idx);
        if base.is_null() {
            return Ok(());
        }
        let chunk_len = self.chunks.chunk_len();
        let total_data = chunk_len * stride;
        if page_offset >= total_data {
            return Ok(());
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
                // strictly via `&A` atomics under `_qpin`.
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
        Ok(())
    }

    fn dirty_pages_in_chunk(&self, chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let Some((region, page_offset)) = self.chunks.chunk_region_with_offset(chunk_idx) else {
            return Ok(Vec::new());
        };
        query_region_dirty_pages(region, page_offset, chunk_idx, |page_off, dst| {
            self.dump_chunk_page_bytes(chunk_idx, page_off, dst)
        })
    }

    fn stage_zero_chunk(&self, chunk_idx: usize) -> Result<StagedChunk, HostError> {
        self.chunks.stage_chunk_with(chunk_idx, |slot_ptr, _| {
            // SAFETY: Fresh private unshared staged region slot.
            unsafe {
                ptr::write(slot_ptr, A::new_zeroed());
            }
        })
    }

    fn stage_chunk_from_bytes(
        &self,
        chunk_idx: usize,
        src: &[u8],
    ) -> Result<StagedChunk, PersistError> {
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
        if stride > 0 && plain > 0 {
            for slot in 0..chunk_len {
                let off = slot * stride;
                A::validate_bytes(&src[off..off + plain])?;
            }
        }
        let staged = self.chunks.stage_chunk_with(chunk_idx, |slot_ptr, slot| {
            // SAFETY: Fresh private unshared staged region slot; validated above.
            unsafe {
                ptr::write(slot_ptr, A::new_zeroed());
                if stride > 0 && plain > 0 {
                    let off = slot * stride;
                    (*slot_ptr).restore_bytes(&src[off..off + plain]);
                }
            }
        })?;
        Ok(staged)
    }

    unsafe fn stage_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        file_offset: u64,
    ) -> Result<StagedChunk, HostError> {
        // SAFETY: Caller guarantees valid mapped bytes for `[A; chunk_len]`
        // (or valid after exclusive overlays on the private `StagedChunk`).
        unsafe {
            self.chunks
                .stage_readonly_private_chunk(chunk_idx, source_id, file_offset)
        }
    }

    fn overlay_staged_chunk_page_bytes(
        &self,
        staged: &mut StagedChunk,
        page_offset: usize,
        page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        let region = staged.region();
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
        let base = region.base as *mut A;
        debug_assert!(!base.is_null());
        let first_slot = page_offset / stride;
        let last_slot = page_end.div_ceil(stride).min(chunk_len);

        if stride <= page_bytes.len()
            && page_offset.is_multiple_of(stride)
            && page_bytes.len().is_multiple_of(stride)
        {
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                A::validate_bytes(&page_bytes[rel..rel + plain])?;
            }
            for slot in first_slot..last_slot {
                let rel = slot * stride - page_offset;
                // SAFETY: `staged` is privately owned (never published to any
                // `ChunkedArray` yet); validated above.
                unsafe {
                    (*base.add(slot)).restore_bytes(&page_bytes[rel..rel + plain]);
                }
            }
        } else if is_atomic_direct_map_compatible::<A>() {
            // Write strictly within `[page_offset..page_end)` so adjacent clean
            // `MAP_PRIVATE` pages are never dirtied on straddling slots.
            // SAFETY: `staged` is privately owned and NEVER published into any
            // `ChunkedArray` yet (zero concurrent readers possible); `A` is
            // sealed `direct_map_compatible` (every bit pattern valid, no
            // sanitization invariants); bounds checked above.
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
                    // SAFETY: Private unshared `staged` chunk slot.
                    unsafe {
                        (*base.add(slot)).snapshot_bytes(&mut slot_buf[..plain]);
                    }
                }
                slot_buf[ov_start - s_start..ov_end - s_start]
                    .copy_from_slice(&page_bytes[ov_start - page_offset..ov_end - page_offset]);
                A::validate_bytes(&slot_buf[..plain])?;
                // SAFETY: Private unshared `staged` chunk slot; validated above.
                unsafe {
                    (*base.add(slot)).restore_bytes(&slot_buf[..plain]);
                }
            }
        }
        Ok(())
    }

    fn write_staged_slot_from_plain_bytes(
        &self,
        staged: &mut StagedChunk,
        slot_in_chunk: usize,
        src: &[u8],
    ) -> Result<(), PersistError> {
        if src.len() != A::PLAIN_SIZE {
            return Err(PersistError::CorruptImage(
                "upgraded atomic slot byte width mismatch",
            ));
        }
        debug_assert!(slot_in_chunk < self.chunks.chunk_len());
        A::validate_bytes(src)?;
        let base = staged.region().base as *mut A;
        // SAFETY: `staged` is privately owned (not yet published) and
        // `slot_in_chunk < chunk_len`; validated above.
        unsafe {
            (*base.add(slot_in_chunk)).restore_bytes(src);
        }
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

/// Lock-free atomic-only column (`atomic` kind).
///
/// Readers and writers both access `&A` through atomic operations; `&mut A` is
/// never formed. Multi-word updates should hold a row lock and bracket relaxed
/// atomic updates with [`SeqLock`](crate::SeqLock).
pub struct AtomicColumn<K: ObjectKind, A: AtomicRow> {
    pub(super) table_id: TableId,
    pub(super) storage: Arc<AtomicStorage<A>>,
    pub(super) _kind: PhantomData<fn() -> K>,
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
        // SAFETY: Every slot of the chunk held a valid `A` before Release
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
        // SAFETY: Every slot of the chunk held a valid `A` before Release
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
