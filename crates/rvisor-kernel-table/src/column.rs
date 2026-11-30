//! The four column kinds (`atomic`, `guarded`, `private`, `frozen`), plus
//! per-row [`LockColumn`], container-owned [`ContainerGuardedColumn`], and
//! either-or-both [`DualGuardedColumn`].
//!
//! # Soundness summary
//! - [`AtomicColumn<K, A>`]: exposes only `&A` (never `&mut A`). Every slot in
//!   a published chunk holds `A::new_zeroed()` before publication (written per
//!   slot, or a zero-filled host region for the types the crate certifies as
//!   all-zero), and reuse resets via `A::reset_atomic(&self)`.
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
use std::sync::{Arc, Mutex, Weak};

use rvisor_kernel_core::{HostError, HostRegion, LockLevel, ObjectKind};

use crate::handle::{AtomicHandle, Handle};
use crate::lock::{
    HeldLockToken, LockAcquirePolicy, LockDomainAccess, LockDomainId, LockOrderError,
    OwnerMismatchError, ReadLockToken, RowLock, ShardedLeafLocks, SnapshotLockAttempt,
    SnapshotRowReadGuard, SnapshotRowWriteGuard, WriteLockToken, register_lock_domain,
    resolve_lock_domain, sealed_lock, unregister_lock_domain,
};
use crate::persist::{
    ColumnDescriptor, ColumnKind, ColumnSpec, DirtyPageSlice, PersistError,
    query_region_dirty_pages,
};
use crate::plain::{
    AtomicRow, CachePadded, Plain, is_atomic_direct_map_compatible, is_atomic_zero_fill_init,
    is_plain_direct_map_compatible, is_plain_zero_fill_init,
};
use crate::quiescence::{OnlinePin, QuiescenceDomain, SnapshotEpochPin};
use crate::storage::{ChunkBacking, ChunkedArray, RegionGuard, StagedChunk, StagedRadix};
use crate::table::{ColumnChunkOps, DraftSlot, Header, LiveSlot, Table, TableId};

// ===========================================================================
// Shared table snapshot synchronization context (for sound `&self` dumps)
// ===========================================================================

pub(crate) trait OwnerColumnSnapshotAccess: Send + Sync {
    /// Load raw packed `AtomicHandle<C>` (`0 == Handle::INVALID`; otherwise
    /// `raw as u32` is the owning container's row index).
    fn owner_raw(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<u64>;

    /// Non-blocking exclusive lock on `attach_locks[shard(row_index)]`,
    /// preventing concurrent `OwnerColumn::attach` while dumping an `INVALID`-
    /// owned slot.
    fn try_lock_attach_exclusive(&self, row_index: u32) -> Option<SnapshotRowWriteGuard<'_>>;
}

struct OwnerColumnSnapshotBinding<C: ObjectKind> {
    owners: Arc<AtomicStorage<AtomicHandle<C>>>,
    attach_locks: Arc<ShardedLeafLocks>,
}

impl<C: ObjectKind> OwnerColumnSnapshotAccess for OwnerColumnSnapshotBinding<C> {
    #[inline]
    fn owner_raw(&self, chunk_idx: usize, slot_in_chunk: usize) -> Option<u64> {
        let ptr = self
            .owners
            .chunks
            .slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Caller holds `SnapshotEpochPin` preventing chunk unmap;
        // every slot in a present `AtomicStorage` chunk is initialized.
        Some(unsafe { (*ptr).as_raw().load(Ordering::Acquire) })
    }

    #[inline]
    fn try_lock_attach_exclusive(&self, row_index: u32) -> Option<SnapshotRowWriteGuard<'_>> {
        self.attach_locks.try_write_shard(row_index)
    }
}

pub(crate) enum PrivateSlotSnapshotGuard<'a> {
    /// Atomically claimed `Parked -> Claimed`; restores `Parked` (`Release`) on drop.
    Claimed(&'a OwnershipWord),
    /// Confirmed `Unbound` while holding exclusive leaf lock blocking `bind_owner`.
    UnboundLocked(#[allow(dead_code)] SnapshotRowWriteGuard<'a>),
}

impl Drop for PrivateSlotSnapshotGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if let Self::Claimed(word) = self {
            let prev = word
                .state
                .swap(OwnershipState::Parked as u32, Ordering::Release);
            debug_assert_eq!(prev, OwnershipState::Claimed as u32);
        }
    }
}

pub(crate) struct OwnershipColumnAccess {
    words: Arc<AtomicStorage<OwnershipWord>>,
    bind_locks: Arc<ShardedLeafLocks>,
}

impl OwnershipColumnAccess {
    fn try_acquire_private_slot(
        &self,
        chunk_idx: usize,
        slot_in_chunk: usize,
        row_index: u32,
    ) -> Result<PrivateSlotSnapshotGuard<'_>, PersistError> {
        let Some(ptr) = self.words.chunks.slot_ptr_split(chunk_idx, slot_in_chunk) else {
            return Err(PersistError::NotQuiesced);
        };
        // SAFETY: Caller holds `SnapshotEpochPin` preventing chunk unmap;
        // every slot in a present `AtomicStorage` chunk is initialized.
        let word = unsafe { &*ptr };
        let st = word.state.load(Ordering::Acquire);
        match st {
            x if x == OwnershipState::Unbound as u32 => {
                let guard = self
                    .bind_locks
                    .try_write_shard(row_index)
                    .ok_or(PersistError::NotQuiesced)?;
                if word.state.load(Ordering::Acquire) == OwnershipState::Unbound as u32 {
                    Ok(PrivateSlotSnapshotGuard::UnboundLocked(guard))
                } else {
                    Err(PersistError::NotQuiesced)
                }
            }
            x if x == OwnershipState::Parked as u32 => {
                word.state
                    .compare_exchange(
                        OwnershipState::Parked as u32,
                        OwnershipState::Claimed as u32,
                        Ordering::Acquire,
                        Ordering::Relaxed,
                    )
                    .map_err(|_| PersistError::NotQuiesced)?;
                Ok(PrivateSlotSnapshotGuard::Claimed(word))
            }
            _ => Err(PersistError::NotQuiesced),
        }
    }
}

/// Shared snapshot synchronization context owned by [`Table<K>`] and referenced
/// by its attached columns so safe `&self` snapshot reads (`dump_full`,
/// `dump_dirty_delta*`, `dirty_pages_for_snapshot`) can verify liveness and
/// acquire non-blocking read protection without aliasing concurrent writers.
pub(crate) struct TableSnapshotCtx {
    pub(crate) quiescence: Arc<QuiescenceDomain>,
    pub(crate) headers: Arc<ChunkedArray<Header>>,
    pub(crate) chunk_shift: u32,
    owner_cols: Mutex<Vec<(LockDomainId, Arc<dyn OwnerColumnSnapshotAccess>)>>,
    ownership_cols: Mutex<Vec<Arc<OwnershipColumnAccess>>>,
}

impl TableSnapshotCtx {
    pub(crate) fn new(
        quiescence: Arc<QuiescenceDomain>,
        headers: Arc<ChunkedArray<Header>>,
        chunk_shift: u32,
    ) -> Self {
        Self {
            quiescence,
            headers,
            chunk_shift,
            owner_cols: Mutex::new(Vec::new()),
            ownership_cols: Mutex::new(Vec::new()),
        }
    }

    pub(crate) fn register_owner_col(
        &self,
        container_lock_domain: LockDomainId,
        access: Arc<dyn OwnerColumnSnapshotAccess>,
    ) {
        self.owner_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((container_lock_domain, access));
    }

    pub(crate) fn register_ownership_col(&self, access: Arc<OwnershipColumnAccess>) {
        self.ownership_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(access);
    }

    fn owner_cols_for(
        &self,
        container_lock_domain: LockDomainId,
    ) -> Vec<Arc<dyn OwnerColumnSnapshotAccess>> {
        self.owner_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|(dom, _)| *dom == container_lock_domain)
            .map(|(_, acc)| Arc::clone(acc))
            .collect()
    }

    fn ownership_cols(&self) -> Vec<Arc<OwnershipColumnAccess>> {
        self.ownership_cols
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Copy, Clone)]
enum PlainDumpPolicy {
    Frozen,
    Guarded {
        lock_domain: LockDomainId,
    },
    ContainerGuarded {
        container_lock_domain: LockDomainId,
    },
    DualGuarded {
        lock_a: LockDomainId,
        lock_b: LockDomainId,
    },
    Private,
}

enum ActiveDumpSync<'a> {
    Frozen,
    AlreadyLocked,
    PerRow(&'a dyn LockDomainAccess),
    Dual {
        a: &'a dyn LockDomainAccess,
        b: &'a dyn LockDomainAccess,
    },
    Container {
        container_lock: &'a dyn LockDomainAccess,
        owner_cols: &'a [Arc<dyn OwnerColumnSnapshotAccess>],
    },
    Private {
        ownership_cols: &'a [Arc<OwnershipColumnAccess>],
    },
}

enum ContainerSlotGuard<'a> {
    Owned(#[allow(dead_code)] SnapshotRowReadGuard<'a>),
    Unowned(#[allow(dead_code)] SnapshotRowWriteGuard<'a>),
}

fn acquire_container_slot_guard<'a>(
    container_lock: &'a dyn LockDomainAccess,
    owner_col: &'a dyn OwnerColumnSnapshotAccess,
    chunk_idx: usize,
    slot: usize,
    row_index: u32,
) -> Result<ContainerSlotGuard<'a>, PersistError> {
    for _ in 0..2 {
        let attach_guard =
            owner_col
                .try_lock_attach_exclusive(row_index)
                .ok_or(PersistError::Busy(
                    "container ownership transition in progress during snapshot",
                ))?;
        let Some(raw) = owner_col.owner_raw(chunk_idx, slot) else {
            return Err(PersistError::Busy(
                "owner column chunk absent during snapshot",
            ));
        };
        if raw == 0 {
            return Ok(ContainerSlotGuard::Unowned(attach_guard));
        }
        drop(attach_guard);

        let container_idx = raw as u32;
        match container_lock.try_read_row(container_idx) {
            SnapshotLockAttempt::Busy => {
                return Err(PersistError::Busy(
                    "container lock write-locked during snapshot",
                ));
            }
            SnapshotLockAttempt::NoSlot => {
                return Err(PersistError::Busy(
                    "container guarding lock slot absent during snapshot",
                ));
            }
            SnapshotLockAttempt::Locked(cg) => {
                if owner_col.owner_raw(chunk_idx, slot) == Some(raw) {
                    return Ok(ContainerSlotGuard::Owned(cg));
                }
            }
        }
    }
    Err(PersistError::Busy(
        "container owner concurrently changing during snapshot",
    ))
}

// ===========================================================================
// 1. AtomicColumn<K, A>
// ===========================================================================

struct AtomicStorage<A: AtomicRow> {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<A>,
    quiescence: Arc<QuiescenceDomain>,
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

// ===========================================================================
// 2. Plain cell storage shared by Guarded, ContainerGuarded, DualGuarded,
//    Private, and Frozen columns
// ===========================================================================

struct PlainStorage<T: Plain> {
    descriptor: ColumnDescriptor,
    chunks: ChunkedArray<UnsafeCell<T>>,
    policy: PlainDumpPolicy,
    snap_ctx: Arc<TableSnapshotCtx>,
}

// SAFETY: Access to `UnsafeCell<T>` inside `PlainStorage` is mediated by
// column-specific synchronization (locks, ownership words, or frozen
// publication + quiescence), including during safe `&self` snapshot reads.
unsafe impl<T: Plain + Send> Send for PlainStorage<T> {}
unsafe impl<T: Plain + Sync> Sync for PlainStorage<T> {}

impl<T: Plain> PlainStorage<T> {
    fn dirty_pages_all_chunks(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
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

// ===========================================================================
// 3. Per-row LockColumn<K> (dense 4B or CachePadded 64B) — NEVER persisted
// ===========================================================================

struct DenseLockStorage {
    descriptor: ColumnDescriptor,
    domain: LockDomainId,
    quiescence: Arc<QuiescenceDomain>,
    chunks: ChunkedArray<RowLock>,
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

struct PaddedLockStorage {
    descriptor: ColumnDescriptor,
    domain: LockDomainId,
    quiescence: Arc<QuiescenceDomain>,
    chunks: ChunkedArray<CachePadded<RowLock>>,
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
    attach_locks: Arc<ShardedLeafLocks>,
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
        let _attach_guard = self.attach_locks.read_shard(row.index);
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
    // Never direct-mappable: every restored word MUST be validated `<= 3` so a
    // corrupt snapshot cannot trigger a panic in `OwnershipState::from_u32`.
    const DIRECT_MAP_COMPATIBLE: bool = false;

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
        self.state.load(Ordering::Acquire).write_plain(dst);
    }

    #[inline]
    fn validate_bytes(src: &[u8]) -> Result<(), PersistError> {
        let v = u32::read_plain(src);
        if v > 3 {
            return Err(PersistError::CorruptImage(
                "invalid OwnershipState value in snapshot",
            ));
        }
        Ok(())
    }

    #[inline]
    fn restore_bytes(&self, src: &[u8]) {
        let v = u32::read_plain(src);
        debug_assert!(
            v <= 3,
            "OwnershipWord::validate_bytes must run before restore"
        );
        self.state.store(v, Ordering::Relaxed);
    }
}

/// Per-row [`OwnershipWord`] column mediating access to [`PrivateColumn`]s on
/// `Table<K>`.
pub struct OwnershipColumn<K: ObjectKind> {
    table_id: TableId,
    words: AtomicColumn<K, OwnershipWord>,
    bind_locks: Arc<ShardedLeafLocks>,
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
        let _bind_guard = self.bind_locks.read_shard(handle.index);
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
        self.add_atomic_column_inner_with_hook(spec, kind, |_| {})
    }

    fn add_atomic_column_inner_with_hook<A: AtomicRow>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
        on_registered: impl FnOnce(&Arc<AtomicStorage<A>>),
    ) -> Result<AtomicColumn<K, A>, HostError> {
        let shift = self.chunk_shift();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            kind,
            A::PLAIN_SIZE,
            core::mem::size_of::<A>(),
            is_atomic_direct_map_compatible::<A>(),
            |descriptor| {
                Arc::new(AtomicStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                    quiescence,
                })
            },
            on_registered,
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
        policy: PlainDumpPolicy,
    ) -> Result<Arc<PlainStorage<T>>, HostError> {
        let shift = self.chunk_shift();
        let snap_ctx = self.snapshot_ctx();
        let (_, storage) = self.register_column_with(
            spec,
            kind,
            T::PLAIN_SIZE,
            core::mem::size_of::<T>(),
            is_plain_direct_map_compatible::<T>(),
            |descriptor| {
                Arc::new(PlainStorage {
                    descriptor,
                    chunks: ChunkedArray::new(shift),
                    policy,
                    snap_ctx,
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
        let domain = LockDomainId::next();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            ColumnKind::LockDense,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<RowLock>(),
            false,
            |descriptor| {
                Arc::new(DenseLockStorage {
                    descriptor,
                    domain,
                    quiescence,
                    chunks: ChunkedArray::new(shift),
                })
            },
            |storage| {
                let weak: Weak<dyn LockDomainAccess> =
                    Arc::downgrade(storage) as Weak<dyn LockDomainAccess>;
                register_lock_domain(domain, weak);
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain,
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
        let domain = LockDomainId::next();
        let quiescence = Arc::clone(self.quiescence());
        let (_, storage) = self.register_column_with_on_state(
            spec,
            ColumnKind::LockPadded,
            core::mem::size_of::<RowLock>(),
            core::mem::size_of::<CachePadded<RowLock>>(),
            false,
            |descriptor| {
                Arc::new(PaddedLockStorage {
                    descriptor,
                    domain,
                    quiescence,
                    chunks: ChunkedArray::new(shift),
                })
            },
            |storage| {
                let weak: Weak<dyn LockDomainAccess> =
                    Arc::downgrade(storage) as Weak<dyn LockDomainAccess>;
                register_lock_domain(domain, weak);
            },
        )?;
        Ok(LockColumn {
            table_id: self.table_id(),
            level,
            domain,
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
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::Guarded,
            PlainDumpPolicy::Guarded { lock_domain },
        )?;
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
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Guarded,
            PlainDumpPolicy::Guarded { lock_domain },
        )?;
        Ok(GuardedColumn {
            table_id: self.table_id(),
            lock_domain,
            storage,
            _kind: PhantomData,
        })
    }

    fn add_owner_column_inner<C: ObjectKind>(
        &self,
        spec: Option<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        let attach_locks = Arc::new(ShardedLeafLocks::new());
        let container_lock_domain = container_lock.domain();
        let snap_ctx = self.snapshot_ctx();
        let attach_locks_reg = Arc::clone(&attach_locks);
        let owners = self.add_atomic_column_inner_with_hook::<AtomicHandle<C>>(
            spec,
            ColumnKind::Owner,
            move |storage| {
                let binding = Arc::new(OwnerColumnSnapshotBinding {
                    owners: Arc::clone(storage),
                    attach_locks: attach_locks_reg,
                });
                snap_ctx.register_owner_col(container_lock_domain, binding);
            },
        )?;
        Ok(OwnerColumn {
            table_id: self.table_id(),
            container_lock_domain,
            owners,
            attach_locks,
        })
    }

    /// Attach an [`OwnerColumn<K, C>`] recording which container row `C` owns
    /// each row of this table (for Guard Form 2).
    pub fn add_owner_column<C: ObjectKind>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        self.add_owner_column_inner(None, container_lock)
    }

    /// Attach a named [`OwnerColumn<K, C>`] with explicit schema metadata.
    pub fn add_named_owner_column<C: ObjectKind>(
        &self,
        spec: impl Into<ColumnSpec>,
        container_lock: &LockColumn<C>,
    ) -> Result<OwnerColumn<K, C>, HostError> {
        self.add_owner_column_inner(Some(spec.into()), container_lock)
    }

    /// Attach a [`ContainerGuardedColumn<C, K, T>`] guarded by the lock of the
    /// container row recorded in `owner_col` (Guard Form 2).
    pub fn add_container_guarded_column<C: ObjectKind, T: Plain>(
        &self,
        container_lock: &LockColumn<C>,
    ) -> Result<ContainerGuardedColumn<C, K, T>, HostError> {
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::ContainerGuarded,
            PlainDumpPolicy::ContainerGuarded {
                container_lock_domain: container_lock.domain(),
            },
        )?;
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
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::ContainerGuarded,
            PlainDumpPolicy::ContainerGuarded {
                container_lock_domain: container_lock.domain(),
            },
        )?;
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
        let storage = self.add_plain_storage::<T>(
            None,
            ColumnKind::DualGuarded,
            PlainDumpPolicy::DualGuarded { lock_a, lock_b },
        )?;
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
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::DualGuarded,
            PlainDumpPolicy::DualGuarded { lock_a, lock_b },
        )?;
        Ok(DualGuardedColumn {
            table_id: self.table_id(),
            lock_a,
            lock_b,
            storage,
            _kind: PhantomData,
        })
    }

    fn add_ownership_column_inner(
        &self,
        spec: Option<ColumnSpec>,
    ) -> Result<OwnershipColumn<K>, HostError> {
        let bind_locks = Arc::new(ShardedLeafLocks::new());
        let snap_ctx = self.snapshot_ctx();
        let bind_locks_reg = Arc::clone(&bind_locks);
        let words = self.add_atomic_column_inner_with_hook::<OwnershipWord>(
            spec,
            ColumnKind::Ownership,
            move |storage| {
                let access = Arc::new(OwnershipColumnAccess {
                    words: Arc::clone(storage),
                    bind_locks: bind_locks_reg,
                });
                snap_ctx.register_ownership_col(access);
            },
        )?;
        Ok(OwnershipColumn {
            table_id: self.table_id(),
            words,
            bind_locks,
        })
    }

    /// Attach an [`OwnershipColumn<K>`] (`Running` / `Parked` / `Claimed`) to
    /// mediate [`PrivateColumn`] access for rows of this table.
    pub fn add_ownership_column(&self) -> Result<OwnershipColumn<K>, HostError> {
        self.add_ownership_column_inner(None)
    }

    /// Attach a named [`OwnershipColumn<K>`] with explicit schema metadata.
    pub fn add_named_ownership_column(
        &self,
        spec: impl Into<ColumnSpec>,
    ) -> Result<OwnershipColumn<K>, HostError> {
        self.add_ownership_column_inner(Some(spec.into()))
    }

    /// Attach a task-private [`PrivateColumn<K, T>`] to this table.
    pub fn add_private_column<T: Plain>(&self) -> Result<PrivateColumn<K, T>, HostError> {
        let storage =
            self.add_plain_storage::<T>(None, ColumnKind::Private, PlainDumpPolicy::Private)?;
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
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Private,
            PlainDumpPolicy::Private,
        )?;
        Ok(PrivateColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }

    /// Attach an immutable-after-publish [`FrozenColumn<K, T>`] to this table.
    pub fn add_frozen_column<T: Plain>(&self) -> Result<FrozenColumn<K, T>, HostError> {
        let storage =
            self.add_plain_storage::<T>(None, ColumnKind::Frozen, PlainDumpPolicy::Frozen)?;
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
        let storage = self.add_plain_storage::<T>(
            Some(spec.into()),
            ColumnKind::Frozen,
            PlainDumpPolicy::Frozen,
        )?;
        Ok(FrozenColumn {
            table_id: self.table_id(),
            storage,
            _kind: PhantomData,
        })
    }
}
