use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_core::HostError;

use crate::lock::{SnapshotLockAttempt, resolve_lock_domain};
use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError, query_region_dirty_pages};
use crate::plain::{Plain, is_plain_direct_map_compatible, is_plain_zero_fill_init};
use crate::storage::{ChunkBacking, ChunkedArray, RegionGuard, StagedChunk, StagedRadix};
use crate::table::ColumnChunkOps;

use super::snapshot::{
    ActiveDumpSync, PlainDumpPolicy, TableSnapshotCtx, acquire_container_slot_guard,
};

// ===========================================================================
// 2. Plain cell storage shared by Guarded, ContainerGuarded, DualGuarded,
//    Private, and Frozen columns
// ===========================================================================

pub(super) struct PlainStorage<T: Plain> {
    pub(super) descriptor: ColumnDescriptor,
    pub(super) chunks: ChunkedArray<UnsafeCell<T>>,
    pub(super) policy: PlainDumpPolicy,
    pub(super) snap_ctx: Arc<TableSnapshotCtx>,
}

// SAFETY: Access to `UnsafeCell<T>` inside `PlainStorage` is mediated by
// column-specific synchronization (locks, ownership words, or frozen
// publication + quiescence), including during safe `&self` snapshot reads.
unsafe impl<T: Plain + Send> Send for PlainStorage<T> {}
unsafe impl<T: Plain + Sync> Sync for PlainStorage<T> {}

impl<T: Plain> PlainStorage<T> {
    pub(super) fn dirty_pages_all_chunks(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let _qpin = self.snap_ctx.quiescence.pin_for_snapshot();
        let mut out = Vec::new();
        for chunk_idx in self.chunks.present_chunk_indices() {
            let mut pages = self.dirty_pages_in_chunk(chunk_idx)?;
            out.append(&mut pages);
        }
        Ok(out)
    }

    /// Pin quiescence and prepare column-level synchronization once per chunk
    /// or page dump so every live slot read is 100% sound against concurrent
    /// writers.
    fn with_prepared_dump_sync<R>(
        &self,
        f: impl FnOnce(&ActiveDumpSync<'_>) -> Result<R, PersistError>,
    ) -> Result<R, PersistError> {
        let _qpin = self.snap_ctx.quiescence.pin_for_snapshot();
        match self.policy {
            PlainDumpPolicy::Frozen => f(&ActiveDumpSync::Frozen),
            PlainDumpPolicy::Guarded { lock_domain } => {
                let Some(lock) = resolve_lock_domain(lock_domain) else {
                    return Err(PersistError::Busy(
                        "guarding lock domain unavailable during snapshot",
                    ));
                };
                let _lpin = lock.pin_quiescence();
                if let Some(res) = lock.try_read_global() {
                    let _g = res
                        .map_err(|()| PersistError::Busy("column write-locked during snapshot"))?;
                    f(&ActiveDumpSync::AlreadyLocked)
                } else {
                    f(&ActiveDumpSync::PerRow(lock.as_ref()))
                }
            }
            PlainDumpPolicy::ContainerGuarded {
                container_lock_domain,
            } => {
                let owner_cols = self.snap_ctx.owner_cols_for(container_lock_domain);
                if owner_cols.is_empty() {
                    return Err(PersistError::Busy(
                        "container-guarded column has no registered OwnerColumn during snapshot",
                    ));
                }
                let Some(c_lock) = resolve_lock_domain(container_lock_domain) else {
                    return Err(PersistError::Busy(
                        "container lock domain unavailable during snapshot",
                    ));
                };
                let _lpin = c_lock.pin_quiescence();
                f(&ActiveDumpSync::Container {
                    container_lock: c_lock.as_ref(),
                    owner_cols: &owner_cols,
                })
            }
            PlainDumpPolicy::DualGuarded { lock_a, lock_b } => {
                let Some(a) = resolve_lock_domain(lock_a) else {
                    return Err(PersistError::Busy(
                        "dual-guarded lock domain unavailable during snapshot",
                    ));
                };
                let Some(b) = resolve_lock_domain(lock_b) else {
                    return Err(PersistError::Busy(
                        "dual-guarded lock domain unavailable during snapshot",
                    ));
                };
                let _apin = a.pin_quiescence();
                let _bpin = b.pin_quiescence();

                if let Some(res_a) = a.try_read_global() {
                    if let Ok(_ga) = res_a {
                        return f(&ActiveDumpSync::AlreadyLocked);
                    }
                    // `lock_a` (GlobalLock) is write-locked; fall back to `lock_b`!
                    if let Some(res_b) = b.try_read_global() {
                        let _gb = res_b.map_err(|()| {
                            PersistError::Busy("dual-guarded column write-locked during snapshot")
                        })?;
                        return f(&ActiveDumpSync::AlreadyLocked);
                    }
                    return f(&ActiveDumpSync::PerRow(b.as_ref()));
                }
                if let Some(res_b) = b.try_read_global() {
                    if let Ok(_gb) = res_b {
                        return f(&ActiveDumpSync::AlreadyLocked);
                    }
                    // `lock_b` (GlobalLock) is write-locked; fall back to `lock_a`!
                    return f(&ActiveDumpSync::PerRow(a.as_ref()));
                }
                f(&ActiveDumpSync::Dual {
                    a: a.as_ref(),
                    b: b.as_ref(),
                })
            }
            PlainDumpPolicy::Private => {
                let ownership_cols = self.snap_ctx.ownership_cols();
                if ownership_cols.is_empty() {
                    return Err(PersistError::NotQuiesced);
                }
                f(&ActiveDumpSync::Private {
                    ownership_cols: &ownership_cols,
                })
            }
        }
    }

    /// Soundly serialize slot `(chunk_idx, slot)` into `dst` (`dst.len() == T::PLAIN_SIZE`).
    ///
    /// Caller MUST hold `SnapshotEpochPin` (via `with_prepared_dump_sync`).
    /// Non-live slots (even `Header` generation) are emitted as deterministic
    /// zeros without ever dereferencing `UnsafeCell<T>`, eliminating any race
    /// with concurrent `alloc_draft` / `DraftSlot` initializers.
    #[inline]
    fn dump_slot_synchronized(
        &self,
        base: *mut UnsafeCell<T>,
        chunk_idx: usize,
        slot: usize,
        dst: &mut [u8],
        sync: &ActiveDumpSync<'_>,
    ) -> Result<(), PersistError> {
        let Some(hdr_ptr) = self.snap_ctx.headers.slot_ptr_split(chunk_idx, slot) else {
            return Ok(());
        };
        // SAFETY: `SnapshotEpochPin` prevents chunk unmap; `hdr_ptr` points to
        // an initialized `Header`.
        let g = unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) };
        if (g & 1) == 0 {
            // Non-live slot (free / DraftSlot / limbo / retired): emit zeros
            // without dereferencing `UnsafeCell<T>`.
            return Ok(());
        }

        let row_index = ((chunk_idx as u32) << self.snap_ctx.chunk_shift) + (slot as u32);
        match sync {
            ActiveDumpSync::Frozen | ActiveDumpSync::AlreadyLocked => {
                // SAFETY:
                // - `Frozen`: initialized before `Release` publication of odd
                //   header generation `g`, immutable while live, and
                //   `SnapshotEpochPin` prevents reuse/unmap.
                // - `AlreadyLocked`: shared read guard on `GlobalLock` held.
                unsafe {
                    (*(*base.add(slot)).get()).write_plain(dst);
                }
                Ok(())
            }
            ActiveDumpSync::PerRow(lock) => {
                let _guard = match lock.try_read_row(row_index) {
                    SnapshotLockAttempt::Locked(g) => g,
                    SnapshotLockAttempt::NoSlot => {
                        return Err(PersistError::Busy(
                            "guarding lock slot absent during snapshot",
                        ));
                    }
                    SnapshotLockAttempt::Busy => {
                        return Err(PersistError::Busy("column write-locked during snapshot"));
                    }
                };
                // SAFETY: Shared read lock `_guard` is held on `row_index` and
                // `SnapshotEpochPin` prevents slot reuse/unmap.
                unsafe {
                    (*(*base.add(slot)).get()).write_plain(dst);
                }
                Ok(())
            }
            ActiveDumpSync::Dual { a, b } => {
                let _guard = match a.try_read_row(row_index) {
                    SnapshotLockAttempt::Locked(ga) => ga,
                    SnapshotLockAttempt::Busy | SnapshotLockAttempt::NoSlot => {
                        match b.try_read_row(row_index) {
                            SnapshotLockAttempt::Locked(gb) => gb,
                            SnapshotLockAttempt::NoSlot => {
                                return Err(PersistError::Busy(
                                    "dual-guarded guarding lock slot absent during snapshot",
                                ));
                            }
                            SnapshotLockAttempt::Busy => {
                                return Err(PersistError::Busy(
                                    "dual-guarded column write-locked during snapshot",
                                ));
                            }
                        }
                    }
                };
                // SAFETY: Writing `DualGuardedColumn` requires BOTH locks;
                // holding a shared read guard on either `a` or `b` rules out
                // any concurrent writer, and `SnapshotEpochPin` prevents slot
                // reuse/unmap.
                unsafe {
                    (*(*base.add(slot)).get()).write_plain(dst);
                }
                Ok(())
            }
            ActiveDumpSync::Container {
                container_lock,
                owner_cols,
            } => {
                if owner_cols.len() == 1 {
                    let _g = acquire_container_slot_guard(
                        *container_lock,
                        owner_cols[0].as_ref(),
                        chunk_idx,
                        slot,
                        row_index,
                    )?;
                    // SAFETY: Either the owning container's row lock is held
                    // shared (with verified stable owner) or row is `INVALID`
                    // with `attach` blocked exclusively on this shard.
                    unsafe {
                        (*(*base.add(slot)).get()).write_plain(dst);
                    }
                    Ok(())
                } else {
                    let mut guards = Vec::with_capacity(owner_cols.len());
                    for oc in *owner_cols {
                        guards.push(acquire_container_slot_guard(
                            *container_lock,
                            oc.as_ref(),
                            chunk_idx,
                            slot,
                            row_index,
                        )?);
                    }
                    // SAFETY: All matching `OwnerColumn`s are guarded against
                    // concurrent container writes or attaches.
                    unsafe {
                        (*(*base.add(slot)).get()).write_plain(dst);
                    }
                    drop(guards);
                    Ok(())
                }
            }
            ActiveDumpSync::Private { ownership_cols } => {
                if ownership_cols.len() == 1 {
                    let _g =
                        ownership_cols[0].try_acquire_private_slot(chunk_idx, slot, row_index)?;
                    // SAFETY: Slot was atomically claimed `Parked -> Claimed`
                    // (or verified `Unbound` with `bind_owner` blocked), ruling
                    // out any concurrent `PrivateOwner` / `ClaimedPrivateGuard`.
                    unsafe {
                        (*(*base.add(slot)).get()).write_plain(dst);
                    }
                    Ok(())
                } else {
                    let mut guards = Vec::with_capacity(ownership_cols.len());
                    for oc in *ownership_cols {
                        guards.push(oc.try_acquire_private_slot(chunk_idx, slot, row_index)?);
                    }
                    // SAFETY: All `OwnershipColumn`s on this table have
                    // claimed/blocked private ownership for this slot.
                    unsafe {
                        (*(*base.add(slot)).get()).write_plain(dst);
                    }
                    drop(guards);
                    Ok(())
                }
            }
        }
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
        self.chunks.ensure_plain_chunk(chunk_idx).map(|_| ())
    }

    fn attach_slab_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<(), HostError> {
        self.chunks
            .attach_slab_plain_chunk(chunk_idx, slab, byte_offset, byte_len)
            .map(|_| ())
    }

    fn is_zero_fill_init(&self) -> bool {
        is_plain_zero_fill_init::<T>()
    }

    fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking> {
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

    fn dump_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) -> Result<(), PersistError> {
        dst.fill(0);
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        self.with_prepared_dump_sync(|sync| {
            let base = self.chunks.chunk_ptr(chunk_idx);
            if base.is_null() {
                return Ok(());
            }
            let chunk_len = self.chunks.chunk_len();
            for slot in 0..chunk_len {
                let off = slot * stride;
                self.dump_slot_synchronized(
                    base,
                    chunk_idx,
                    slot,
                    &mut dst[off..off + plain],
                    sync,
                )?;
            }
            Ok(())
        })
    }

    fn dump_chunk_page_bytes(
        &self,
        chunk_idx: usize,
        page_offset: usize,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        dst.fill(0);
        let stride = core::mem::size_of::<T>();
        let plain = T::PLAIN_SIZE;
        if stride == 0 || plain == 0 {
            return Ok(());
        }
        self.with_prepared_dump_sync(|sync| {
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
                    self.dump_slot_synchronized(
                        base,
                        chunk_idx,
                        slot,
                        &mut dst[rel..rel + plain],
                        sync,
                    )?;
                }
            } else {
                let mut slot_buf = vec![0u8; stride];
                for slot in first_slot..last_slot {
                    slot_buf.fill(0);
                    self.dump_slot_synchronized(
                        base,
                        chunk_idx,
                        slot,
                        &mut slot_buf[..plain],
                        sync,
                    )?;
                    let s_start = slot * stride;
                    let s_end = s_start + stride;
                    let ov_start = s_start.max(page_offset);
                    let ov_end = s_end.min(page_end);
                    dst[ov_start - page_offset..ov_end - page_offset]
                        .copy_from_slice(&slot_buf[ov_start - s_start..ov_end - s_start]);
                }
            }
            Ok(())
        })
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
                ptr::write(slot_ptr, UnsafeCell::new(T::zeroed()));
            }
        })
    }

    fn stage_chunk_from_bytes(
        &self,
        chunk_idx: usize,
        src: &[u8],
    ) -> Result<StagedChunk, PersistError> {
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
        let staged = self.chunks.stage_chunk_with(chunk_idx, |slot_ptr, slot| {
            let val = if stride > 0 && plain > 0 {
                let off = slot * stride;
                T::read_plain(&src[off..off + plain])
            } else {
                T::zeroed()
            };
            // SAFETY: Fresh private unshared staged region slot.
            unsafe {
                ptr::write(slot_ptr, UnsafeCell::new(val));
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
        // SAFETY: Caller guarantees valid mapped bytes for `[UnsafeCell<T>; chunk_len]`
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
        let base = region.base as *mut UnsafeCell<T>;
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
                // SAFETY: `staged` is privately owned (never published into any
                // `ChunkedArray` yet); complete slot in page.
                unsafe {
                    ptr::write((*base.add(slot)).get(), val);
                }
            }
        } else if is_plain_direct_map_compatible::<T>() {
            // Write strictly within `[page_offset..page_end)` so adjacent clean
            // `MAP_PRIVATE` pages are never dirtied on straddling slots.
            // SAFETY: `staged` is privately owned and NEVER published into any
            // `ChunkedArray` yet (zero concurrent readers possible); `T` is
            // sealed `direct_map_compatible` (every bit pattern valid); bounds
            // checked above.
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
                        (*(*base.add(slot)).get()).write_plain(&mut slot_buf[..plain]);
                    }
                }
                slot_buf[ov_start - s_start..ov_end - s_start]
                    .copy_from_slice(&page_bytes[ov_start - page_offset..ov_end - page_offset]);
                let val = T::read_plain(&slot_buf[..plain]);
                // SAFETY: Private unshared `staged` chunk slot.
                unsafe {
                    ptr::write((*base.add(slot)).get(), val);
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
        if src.len() != T::PLAIN_SIZE {
            return Err(PersistError::CorruptImage(
                "upgraded plain slot byte width mismatch",
            ));
        }
        debug_assert!(slot_in_chunk < self.chunks.chunk_len());
        let val = T::read_plain(src);
        let base = staged.region().base as *mut UnsafeCell<T>;
        // SAFETY: `staged` is privately owned (not yet published) and
        // `slot_in_chunk < chunk_len`.
        unsafe {
            ptr::write((*base.add(slot_in_chunk)).get(), val);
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
