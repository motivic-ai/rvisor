use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{HostError, HostRegion, ObjectKind};

use crate::column::TableSnapshotCtx;
use crate::handle::Handle;
use crate::persist::{ColumnDescriptor, ColumnKind, ColumnSpec};
use crate::plain::CachePadded;
use crate::quiescence::{OnlinePin, QuiescenceDomain, RegisteredThread};
use crate::storage::{ChunkedArray, DIRECT_CHUNKS};

use super::config::{
    ChunkDirEntry, ChunkState, ColumnChunkOps, Header, RETIRED_GEN, TableConfig, TableId,
    TableSetId, TableStats,
};
use super::magazine::{ColumnSnapshot, LIMBO_DRAIN_THRESHOLD, TableAllocState, ThreadMag};
use super::slot::{DraftSlot, LiveSlot};

/// Generation-header table for objects of kind `K`.
///
/// Owns the generation-only [`Header`] chunks, the chunk directory, per-chunk
/// free lists, per-thread allocation magazines, and limbo reclamation lists.
/// Data and lock columns are attached via `add_*_column` methods (see
/// [`column`](crate::column)).
pub struct Table<K: ObjectKind> {
    pub(super) table_set_id: TableSetId,
    pub(super) table_id: TableId,
    pub(super) schema_version: u32,
    pub(super) quiescence: Arc<QuiescenceDomain>,
    pub(super) chunk_shift: u32,
    pub(super) chunk_len: u32,
    pub(super) chunk_mask: u32,
    pub(super) initial_generation: u32,
    pub(super) release_empty_chunks: bool,
    pub(super) headers: Arc<ChunkedArray<Header>>,
    pub(super) snap_ctx: Arc<TableSnapshotCtx>,
    /// Lock-free snapshot of registered columns for hot-path `alloc_draft`.
    pub(super) columns_snapshot: AtomicPtr<ColumnSnapshot>,
    /// Bit `i` (`i < DIRECT_CHUNKS`) is set when direct chunk `i` was freshly
    /// allocated from a zero-filled `Host::alloc_region` with `gen_floor == 0`,
    /// allowing `alloc_draft` to skip redundant zero-writes on never-used
    /// (`cur_even == 0`) slots of zero-fill-certified columns.
    pub(super) fresh_zero_direct: AtomicU32,
    pub(super) state: Mutex<TableAllocState>,
    pub(super) mag_mask: usize,
    pub(super) mags: Box<[CachePadded<Mutex<ThreadMag>>]>,
    pub(super) _kind: PhantomData<fn() -> K>,
}

// SAFETY: `columns_snapshot` points to an immutable `ColumnSlice` owned by
// `Table` until `Drop` (all column ops are `Send + Sync`).
unsafe impl<K: ObjectKind> Send for Table<K> {}
unsafe impl<K: ObjectKind> Sync for Table<K> {}

impl<K: ObjectKind> Table<K> {
    /// Create a standalone [`Table<K>`] with its own fresh [`TableSetId`] and
    /// default `schema_version = 1`.
    pub fn new(quiescence: Arc<QuiescenceDomain>, config: TableConfig) -> Self {
        Self::with_set_and_schema_version(TableSetId::next(), quiescence, config, 1)
    }

    /// Create a standalone [`Table<K>`] with an explicit `schema_version`.
    pub fn with_schema_version(
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
        schema_version: u32,
    ) -> Self {
        Self::with_set_and_schema_version(TableSetId::next(), quiescence, config, schema_version)
    }

    /// Create a [`Table<K>`] scoped to `table_set_id` with default
    /// `schema_version = 1`.
    pub fn with_set(
        table_set_id: TableSetId,
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
    ) -> Self {
        Self::with_set_and_schema_version(table_set_id, quiescence, config, 1)
    }

    /// Create a [`Table<K>`] scoped to `table_set_id` with an explicit
    /// `schema_version`.
    pub fn with_set_and_schema_version(
        table_set_id: TableSetId,
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
        schema_version: u32,
    ) -> Self {
        assert!(
            (config.initial_generation & 1) == 0 && config.initial_generation <= RETIRED_GEN,
            "initial_generation ({}) must be even and <= RETIRED_GEN ({RETIRED_GEN})",
            config.initial_generation
        );
        assert!(
            config.magazine_shards.is_power_of_two(),
            "magazine_shards must be a non-zero power of two"
        );
        let chunk_len = 1u32 << config.chunk_shift;
        let mut mags = Vec::with_capacity(config.magazine_shards);
        for _ in 0..config.magazine_shards {
            mags.push(CachePadded::new(Mutex::new(ThreadMag::new())));
        }
        let initial_cols = Box::into_raw(Box::new(ColumnSnapshot(Vec::new().into_boxed_slice())));
        let headers = Arc::new(ChunkedArray::new(config.chunk_shift));
        let snap_ctx = Arc::new(TableSnapshotCtx::new(
            Arc::clone(&quiescence),
            Arc::clone(&headers),
            config.chunk_shift,
        ));
        Self {
            table_set_id,
            table_id: TableId::next(),
            schema_version,
            quiescence,
            chunk_shift: config.chunk_shift,
            chunk_len,
            chunk_mask: chunk_len - 1,
            initial_generation: config.initial_generation,
            release_empty_chunks: config.release_empty_chunks,
            headers,
            snap_ctx,
            columns_snapshot: AtomicPtr::new(initial_cols),
            fresh_zero_direct: AtomicU32::new(0),
            state: Mutex::new(TableAllocState {
                chunks: Vec::new(),
                chunk_free: Vec::new(),
                chunk_in_flight: Vec::new(),
                chunk_allocated_since_baseline: Vec::new(),
                columns: Vec::new(),
                next_persisted_col_id: 1,
                next_lock_col_id: 0x8000_0001,
                last_snapshot_digest: 0,
                retired_column_snapshots: Vec::new(),
                pending_releases: Vec::new(),
                restored_live_base: 0,
                retired_total: 0,
            }),
            mag_mask: config.magazine_shards - 1,
            mags: mags.into_boxed_slice(),
            _kind: PhantomData,
        }
    }

    #[inline]
    pub fn table_set_id(&self) -> TableSetId {
        self.table_set_id
    }

    #[inline]
    pub fn table_id(&self) -> TableId {
        self.table_id
    }

    #[inline]
    pub fn schema_version(&self) -> u32 {
        self.schema_version
    }

    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        &self.quiescence
    }

    #[inline]
    pub fn chunk_shift(&self) -> u32 {
        self.chunk_shift
    }

    #[inline]
    pub fn chunk_len(&self) -> u32 {
        self.chunk_len
    }

    #[inline]
    pub(crate) fn snapshot_ctx(&self) -> Arc<TableSnapshotCtx> {
        Arc::clone(&self.snap_ctx)
    }

    #[inline]
    pub(crate) fn split_index(&self, index: u32) -> (usize, usize) {
        let idx = index as usize;
        (idx >> self.chunk_shift, idx & (self.chunk_mask as usize))
    }

    /// Build a deterministic [`ColumnDescriptor`] and register the column built
    /// by `make_col` atomically under `self.state`.
    pub(crate) fn register_column_with<C, F>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
        elem_size: usize,
        elem_stride: usize,
        direct_map_compatible: bool,
        make_col: F,
    ) -> Result<(ColumnDescriptor, Arc<C>), HostError>
    where
        C: ColumnChunkOps + 'static,
        F: FnOnce(ColumnDescriptor) -> Arc<C>,
    {
        self.register_column_with_on_state(
            spec,
            kind,
            elem_size,
            elem_stride,
            direct_map_compatible,
            make_col,
            |_| {},
        )
    }

    /// Build a deterministic [`ColumnDescriptor`], ensure chunks for all
    /// currently `Present` chunks, invoke `on_registered(&col)` while
    /// `self.state` is STILL held, and atomically publish the column.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn register_column_with_on_state<C, F, H>(
        &self,
        spec: Option<ColumnSpec>,
        kind: ColumnKind,
        elem_size: usize,
        elem_stride: usize,
        direct_map_compatible: bool,
        make_col: F,
        on_registered: H,
    ) -> Result<(ColumnDescriptor, Arc<C>), HostError>
    where
        C: ColumnChunkOps + 'static,
        F: FnOnce(ColumnDescriptor) -> Arc<C>,
        H: FnOnce(&Arc<C>),
    {
        assert!(
            elem_size <= elem_stride,
            "column elem_size ({elem_size}) exceeds elem_stride ({elem_stride})"
        );
        let mut st = self.state.lock().unwrap();
        let persisted = kind.is_persisted();
        let auto_id = if persisted {
            let id = st.next_persisted_col_id;
            st.next_persisted_col_id = st
                .next_persisted_col_id
                .checked_add(1)
                .expect("persisted column ID overflow");
            id
        } else {
            let id = st.next_lock_col_id;
            st.next_lock_col_id = st
                .next_lock_col_id
                .checked_add(1)
                .expect("lock column ID overflow");
            id
        };

        let (name, column_id, schema_version) = match spec {
            Some(s) => (
                s.name,
                s.id.unwrap_or(auto_id),
                s.schema_version.unwrap_or(self.schema_version),
            ),
            None => {
                let default_name = if persisted {
                    format!("col_{auto_id}")
                } else {
                    format!("lock_{}", auto_id & 0x7FFF_FFFF)
                };
                (default_name, auto_id, self.schema_version)
            }
        };

        assert!(
            name != "__header",
            "column name `__header` is reserved for the built-in Header column"
        );
        assert!(
            !st.columns.iter().any(|c| c.descriptor().name == name),
            "duplicate column name `{name}` on Table<{}>",
            K::NAME
        );
        if persisted {
            assert!(
                column_id != 0
                    && !st
                        .columns
                        .iter()
                        .any(|c| c.descriptor().persisted && c.descriptor().column_id == column_id),
                "duplicate or reserved persisted column_id `{column_id}` on Table<{}>",
                K::NAME
            );
        }

        let descriptor = ColumnDescriptor {
            column_id,
            name,
            kind,
            elem_size: u32::try_from(elem_size).expect("column elem_size exceeds u32::MAX"),
            elem_stride: u32::try_from(elem_stride).expect("column elem_stride exceeds u32::MAX"),
            schema_version,
            persisted,
            direct_map_compatible: persisted && direct_map_compatible,
        };

        let col = make_col(descriptor.clone());
        let dyn_col: Arc<dyn ColumnChunkOps> = col.clone();
        for (chunk_idx, entry) in st.chunks.iter().enumerate() {
            if entry.state == ChunkState::Present
                && let Err(err) = dyn_col.ensure_chunk(chunk_idx)
            {
                dyn_col.clear_all_chunks_for_rollback();
                return Err(err);
            }
        }
        // Register snapshot/lock-domain hooks BEFORE publishing the column or
        // releasing `self.state` so no concurrent snapshot can observe a window
        // where the column handle exists without its synchronization binding.
        on_registered(&col);
        st.columns.push(dyn_col);
        let new_snap = Box::into_raw(Box::new(ColumnSnapshot(
            st.columns.clone().into_boxed_slice(),
        )));
        let old_snap = self.columns_snapshot.swap(new_snap, Ordering::Release);
        if !old_snap.is_null() {
            // Keep old snapshot pointer alive until `Table::drop` so concurrent
            // lock-free `alloc_draft` readers never see freed memory.
            st.retired_column_snapshots.push(old_snap);
        }
        Ok((descriptor, col))
    }

    /// Resolve a [`Handle<K>`] under an [`OnlinePin`] into a validated
    /// [`LiveSlot`] (one chunk lookup + one `Acquire` generation compare).
    ///
    /// Returns `None` if `handle` is invalid, its chunk is absent, or the
    /// header generation does not match `handle.generation`.
    #[inline]
    pub fn resolve<'a>(
        &'a self,
        _pin: &'a OnlinePin<'_>,
        handle: Handle<K>,
    ) -> Option<LiveSlot<'a, K>> {
        if !handle.is_valid() {
            return None;
        }
        let (chunk_idx, slot_in_chunk) = self.split_index(handle.index);
        let hdr_ptr = self.headers.slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: `hdr_ptr` belongs to a published chunk and `_pin` guarantees
        // this thread is online so the chunk cannot be unmapped while `_pin` is
        // alive.
        let cur_gen = unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) };
        if cur_gen != handle.generation {
            return None;
        }
        Some(LiveSlot {
            table_id: self.table_id,
            handle,
            chunk_idx,
            slot_in_chunk,
            _lifetime: PhantomData,
        })
    }

    /// Check whether `handle` currently resolves to a live row (without
    /// returning a table borrow).
    #[inline]
    pub fn is_live(&self, handle: Handle<K>) -> bool {
        if !handle.is_valid() {
            return false;
        }
        let Some(hdr_ptr) = self.headers.slot_ptr(handle.index) else {
            return false;
        };
        // SAFETY: Header chunk is initialized before publication; caller is
        // only reading an atomic generation word.
        let cur_gen = unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) };
        cur_gen == handle.generation
    }

    /// Read the raw generation word currently stored in `Header[index]`, or
    /// `None` if `index`'s chunk is absent.
    pub fn generation_of(&self, index: u32) -> Option<u32> {
        let hdr_ptr = self.headers.slot_ptr(index)?;
        // SAFETY: `hdr_ptr` points to an initialized `Header` in a present chunk.
        Some(unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) })
    }

    /// Allocate an unpublished [`DraftSlot`] whose header generation is still
    /// **even** and whose registered columns have all been cleanly
    /// zero-initialized.
    ///
    /// Steady-state allocations hit only this thread's magazine and a lock-free
    /// column list load — zero global mutex contention.
    pub fn alloc_draft(&self, thread: &RegisteredThread) -> Result<DraftSlot<'_, K>, HostError> {
        let (idx, mag_idx) = self.pop_free_slot(thread)?;
        let (chunk_idx, slot_in_chunk) = self.split_index(idx);

        let hdr_ptr = self
            .headers
            .slot_ptr_split(chunk_idx, slot_in_chunk)
            .expect("allocated slot chunk must be present");
        // SAFETY: Slot `idx` is exclusively owned by this draft (popped from
        // free list after quiescence).
        let cur_even = unsafe { (*hdr_ptr).generation.load(Ordering::Relaxed) };
        debug_assert!(
            (cur_even & 1) == 0 && cur_even < RETIRED_GEN,
            "allocated slot {idx} has unexpected generation {cur_even}"
        );

        // Lock-free read of column list: cleanly initialize every registered
        // column for this slot so reuse never exposes stale or base-image bytes.
        // For a never-used slot (`cur_even == 0`) in a freshly allocated
        // zero-filled direct chunk, zero-fill-certified columns are already
        // zero in the OS zero page — skipping redundant zero writes avoids
        // faulting untouched column pages at sandbox start-up.
        let skip_zero_cols = cur_even == 0
            && chunk_idx < DIRECT_CHUNKS
            && (self.fresh_zero_direct.load(Ordering::Acquire) & (1u32 << chunk_idx)) != 0;
        let cols_ptr = self.columns_snapshot.load(Ordering::Acquire);
        // SAFETY: `cols_ptr` points to an immutable `ColumnSnapshot` kept alive
        // until `Table::drop`.
        let cols = unsafe { &(*cols_ptr).0 };
        for col in cols.iter() {
            if !(skip_zero_cols && col.is_zero_fill_init()) {
                col.init_slot_zero(chunk_idx, slot_in_chunk);
            }
        }

        Ok(DraftSlot {
            table: self,
            thread_mag_idx: mag_idx,
            index: idx,
            chunk_idx,
            slot_in_chunk,
            even_gen: cur_even,
            published: false,
        })
    }

    /// Convenience shortcut: allocate a zero-initialized row and immediately
    /// publish it as a live [`Handle<K>`].
    pub fn alloc(&self, thread: &RegisteredThread) -> Result<Handle<K>, HostError> {
        Ok(self.alloc_draft(thread)?.publish())
    }

    /// Free a live row by [`Handle<K>`].
    ///
    /// Atomically bumps `Header[idx].generation` from odd to even (`SeqCst`),
    /// making the handle stale immediately and preventing double-frees. Actual
    /// slot reuse waits until every online thread passes a quiescent point.
    /// If the slot reached [`MAX_LIVE_GEN`], its generation becomes
    /// [`RETIRED_GEN`] (even) and it is permanently retired.
    ///
    /// Returns `true` if this call freed the live row, or `false` if `handle`
    /// was already stale/freed.
    pub fn free(&self, thread: &RegisteredThread, handle: Handle<K>) -> bool {
        if !handle.is_valid() {
            return false;
        }
        let (chunk_idx, slot_in_chunk) = self.split_index(handle.index);
        let Some(hdr_ptr) = self.headers.slot_ptr_split(chunk_idx, slot_in_chunk) else {
            return false;
        };

        let next_even = handle
            .generation
            .checked_add(1)
            .expect("live gen <= MAX_LIVE_GEN");
        debug_assert!((next_even & 1) == 0 && next_even <= RETIRED_GEN);

        // SAFETY: `hdr_ptr` belongs to a present chunk; atomic CAS guarantees
        // at most one caller can free a given live handle.
        let cas = unsafe {
            (*hdr_ptr).generation.compare_exchange(
                handle.generation,
                next_even,
                Ordering::SeqCst,
                Ordering::Acquire,
            )
        };
        if cas.is_err() {
            return false;
        }

        // Capture retirement epoch AFTER the SeqCst header CAS (which already
        // provides the full SeqCst barrier ordering the even-header store
        // before loading `global_epoch`).
        let retire_epoch = self.quiescence.current_epoch_after_seqcst();

        let mag_idx = thread.slot_id() & self.mag_mask;
        let mut should_drain = false;
        {
            let mut mag = self.mags[mag_idx].lock().unwrap();
            mag.live_delta -= 1;
            mag.limbo.push((handle.index, retire_epoch));
            mag.frees_since_drain += 1;
            if mag.frees_since_drain >= LIMBO_DRAIN_THRESHOLD {
                mag.frees_since_drain = 0;
                should_drain = true;
            }
        }

        if should_drain {
            // Drain items already below `safe_epoch` first without touching
            // the global quiescence coordinator; only try advancing if unreclaimed
            // items remain in limbo.
            let remaining = self.drain_magazine_limbo(mag_idx, false);
            if remaining >= LIMBO_DRAIN_THRESHOLD {
                let _ = self.quiescence.try_advance();
                let _ = self.drain_magazine_limbo(mag_idx, false);
            }
        }

        true
    }

    /// Scan every live row in the table using **only** the chunk directory and
    /// the generation header array (odd generation = live).
    pub fn for_each_live(&self, mut f: impl FnMut(Handle<K>)) {
        let present_chunks: Vec<usize> = {
            let st = self.state.lock().unwrap();
            st.chunks
                .iter()
                .enumerate()
                .filter_map(|(i, e)| (e.state == ChunkState::Present).then_some(i))
                .collect()
        };

        for chunk_idx in present_chunks {
            let base = self.headers.chunk_ptr(chunk_idx);
            if base.is_null() {
                continue;
            }
            let base_row = (chunk_idx as u32) << self.chunk_shift;
            for slot in 0..self.chunk_len {
                // SAFETY: Chunk is present and holds `chunk_len` initialized `Header`s.
                let cur_gen = unsafe {
                    (*base.add(slot as usize))
                        .generation
                        .load(Ordering::Acquire)
                };
                if (cur_gen & 1) == 1 {
                    f(Handle::from_raw_parts(base_row + slot, cur_gen));
                }
            }
        }
    }

    /// Drain ready limbo items across all magazines and reclaim any chunks
    /// whose retirement epoch has passed quiescence.
    ///
    /// Does not flush warm per-thread magazines (use [`Self::flush_for_snapshot`]
    /// at snapshot safe points).
    pub fn poll_reclaim(&self) {
        let _ = self.quiescence.try_advance();
        for mag_idx in 0..self.mags.len() {
            let _ = self.drain_magazine_limbo(mag_idx, false);
        }
        self.reap_pending_chunk_releases();
    }

    /// Flush every per-thread magazine and all quiescent limbo entries back
    /// into per-chunk free state (snapshot safe-point hook, hazard O:D5.3),
    /// releasing any now-empty chunks after quiescence.
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        let _ = thread.quiesce_and_advance();
        for mag_idx in 0..self.mags.len() {
            let _ = self.drain_magazine_limbo(mag_idx, true);
        }
        // Advancing quiescence once more allows any chunk detached during this
        // flush to be immediately released if no other online threads block it.
        let _ = thread.quiesce_and_advance();
        self.reap_pending_chunk_releases();
    }

    /// Read a snapshot copy of the chunk directory (with exact per-chunk
    /// `live_count` computed).
    pub fn chunk_directory(&self) -> Vec<ChunkDirEntry> {
        let st = self.state.lock().unwrap();
        let mut dir = st.chunks.clone();
        for (i, entry) in dir.iter_mut().enumerate() {
            entry.live_count = st.chunk_in_flight[i];
        }
        drop(st);

        // Subtract free and limbo slots currently held in per-thread magazines.
        for mag_cell in &self.mags {
            let mag = mag_cell.lock().unwrap();
            for &idx in &mag.free {
                let (c, _) = self.split_index(idx);
                if c < dir.len() {
                    dir[c].live_count = dir[c].live_count.saturating_sub(1);
                }
            }
            for &(idx, _) in &mag.limbo {
                let (c, _) = self.split_index(idx);
                if c < dir.len() {
                    dir[c].live_count = dir[c].live_count.saturating_sub(1);
                }
            }
        }
        dir
    }

    /// Return the [`HostRegion`] backing header chunk `chunk_idx`, if present.
    pub fn header_chunk_region(&self, chunk_idx: usize) -> Option<HostRegion> {
        self.headers.chunk_region(chunk_idx)
    }

    /// Current table statistics (live rows, retired rows, chunks, bytes).
    pub fn stats(&self) -> TableStats {
        let (
            present,
            releasing,
            retired_chunks,
            directory_entries,
            col_bytes,
            retired_rows,
            base_live,
        ) = {
            let st = self.state.lock().unwrap();
            let mut present = 0;
            let mut releasing = 0;
            let mut retired_chunks = 0;
            for e in &st.chunks {
                match e.state {
                    ChunkState::Present => present += 1,
                    ChunkState::Releasing => releasing += 1,
                    ChunkState::Retired => retired_chunks += 1,
                    ChunkState::Absent => {}
                }
            }
            let col_bytes: usize = st.columns.iter().map(|c| c.allocated_bytes()).sum();
            (
                present,
                releasing,
                retired_chunks,
                st.chunks.len(),
                col_bytes,
                st.retired_total,
                st.restored_live_base,
            )
        };

        let mut live_sum = base_live;
        for mag_cell in &self.mags {
            live_sum += mag_cell.lock().unwrap().live_delta;
        }

        TableStats {
            live_rows: live_sum.max(0) as usize,
            retired_rows,
            present_chunks: present,
            releasing_chunks: releasing,
            retired_chunks,
            directory_entries,
            header_bytes: self.headers.allocated_bytes(),
            column_bytes: col_bytes,
        }
    }

    /// Attach a read-only private mapped header chunk (for base-image restore
    /// tests and snapshots).
    ///
    /// # Safety
    /// The source bytes must contain valid `Header` generation words matching
    /// `live_count`.
    pub unsafe fn attach_readonly_private_header_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        offset: u64,
        live_count: u32,
        gen_floor: u32,
    ) -> Result<HostRegion, HostError> {
        let mut st = self.state.lock().unwrap();
        while st.chunks.len() <= chunk_idx {
            st.chunks.push(ChunkDirEntry {
                state: ChunkState::Absent,
                gen_floor: self.initial_generation,
                live_count: 0,
                retired_count: 0,
                dirty: false,
            });
            st.chunk_free.push(Vec::new());
            st.chunk_in_flight.push(0);
            st.chunk_allocated_since_baseline.push(false);
        }
        // SAFETY: Caller guarantees valid mapped `Header` bytes.
        let region = unsafe {
            self.headers
                .attach_readonly_private_chunk(chunk_idx, source_id, offset)?
        };
        st.chunks[chunk_idx] = ChunkDirEntry {
            state: ChunkState::Present,
            gen_floor,
            live_count,
            retired_count: 0,
            dirty: false,
        };
        st.chunk_in_flight[chunk_idx] = live_count;
        st.chunk_allocated_since_baseline[chunk_idx] = false;
        st.restored_live_base += live_count as i64;
        if chunk_idx < DIRECT_CHUNKS {
            self.fresh_zero_direct
                .fetch_and(!(1u32 << chunk_idx), Ordering::Release);
        }
        Ok(region)
    }

    /// Validate that `handle` is live in `self` (used internally by lock guards)
    /// and return `(chunk_idx, slot_in_chunk, header_ptr)` so lock guards can
    /// re-validate generation after locking without repeating the chunk lookup.
    #[inline]
    pub(crate) fn verify_handle_live_with_hdr(
        &self,
        handle: Handle<K>,
    ) -> Option<(usize, usize, *const Header)> {
        if !handle.is_valid() {
            return None;
        }
        let (chunk_idx, slot_in_chunk) = self.split_index(handle.index);
        let hdr_ptr = self.headers.slot_ptr_split(chunk_idx, slot_in_chunk)?;
        // SAFETY: Present chunk header is initialized; atomic Acquire load.
        let cur_gen = unsafe { (*hdr_ptr).generation.load(Ordering::Acquire) };
        if cur_gen == handle.generation {
            Some((chunk_idx, slot_in_chunk, hdr_ptr as *const Header))
        } else {
            None
        }
    }

    /// Validate that `handle` is live in `self` (used internally by lock guards).
    #[inline]
    pub(crate) fn verify_handle_live(&self, handle: Handle<K>) -> Option<(usize, usize)> {
        self.verify_handle_live_with_hdr(handle)
            .map(|(c, s, _)| (c, s))
    }
}

impl<K: ObjectKind> Drop for Table<K> {
    fn drop(&mut self) {
        let cur_snap = self
            .columns_snapshot
            .swap(ptr::null_mut(), Ordering::AcqRel);
        if !cur_snap.is_null() {
            // SAFETY: `cur_snap` was produced by `Box::into_raw` and `Table` is
            // being exclusively dropped.
            unsafe {
                drop(Box::from_raw(cur_snap));
            }
        }
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        for ptr in st.retired_column_snapshots.drain(..) {
            // SAFETY: Each pointer was created via `Box::into_raw` and `Table`
            // is being exclusively dropped.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
        st.pending_releases.clear();
    }
}
