use core::marker::PhantomData;
use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_core::{ObjectKind, host};

use crate::persist::{
    ChunkFreeState, ColumnDescriptor, ColumnDirtyPages, DeltaChunkInput, DeltaChunkMode,
    DirtyPageSlice, FullChunkInput, PersistError, SNAPSHOT_PAGE_SIZE, TableBaseLayout,
    TableDirtySnapshot, TableSchemaDescriptor, TableSchemaUpgrade, TableSnapshotInfo,
    encode_delta_image, encode_full_image, is_all_zero, parse_base_layout,
    query_region_dirty_pages,
};
use crate::storage::StagedChunk;

use super::config::{ChunkDirEntry, ChunkState, ColumnChunkOps, Header, RETIRED_GEN};
use super::core::Table;
use super::magazine::TableAllocState;
use super::restore::RestoreSource;

impl<K: ObjectKind> Table<K> {
    // -----------------------------------------------------------------------
    // Package S2: Table Persistence (Schema, Dirty Pages, Dump, Restore)
    // -----------------------------------------------------------------------

    /// Return the table-level [`TableSchemaDescriptor`] for snapshot validation
    /// and schema upgrade hooks.
    ///
    /// Only persisted columns appear in [`TableSchemaDescriptor::columns`];
    /// [`LockColumn`](crate::LockColumn)s are never persisted.
    pub fn schema_descriptor(&self) -> TableSchemaDescriptor {
        let st = self.state.lock().unwrap();
        self.schema_descriptor_locked(&st)
    }

    pub(super) fn schema_descriptor_locked(&self, st: &TableAllocState) -> TableSchemaDescriptor {
        let columns = st
            .columns
            .iter()
            .filter(|c| c.descriptor().persisted)
            .map(|c| c.descriptor().clone())
            .collect();
        TableSchemaDescriptor {
            kind_id: K::KIND_ID,
            kind_name: K::NAME.to_owned(),
            schema_version: self.schema_version,
            chunk_shift: self.chunk_shift,
            header: ColumnDescriptor::header(self.schema_version),
            columns,
        }
    }

    /// Return persistence descriptors for the built-in `Header` column AND
    /// every registered column (including non-persisted `LockColumn`s with
    /// `persisted == false`).
    pub fn all_column_descriptors(&self) -> Vec<ColumnDescriptor> {
        let st = self.state.lock().unwrap();
        let mut out = Vec::with_capacity(1 + st.columns.len());
        out.push(ColumnDescriptor::header(self.schema_version));
        for col in &st.columns {
            out.push(col.descriptor().clone());
        }
        out
    }

    /// Returns `true` if all per-thread magazines, limbo lists, and pending
    /// chunk releases have been flushed (as guaranteed after
    /// [`Self::flush_for_snapshot`] at a stop-the-world safe point).
    pub fn is_quiesced_for_snapshot(&self) -> bool {
        {
            let st = self.state.lock().unwrap();
            if !st.pending_releases.is_empty()
                || st.chunks.iter().any(|c| c.state == ChunkState::Releasing)
            {
                return false;
            }
        }
        for mag_cell in &self.mags {
            let mag = mag_cell.lock().unwrap();
            if !mag.free.is_empty() || !mag.limbo.is_empty() {
                return false;
            }
        }
        true
    }

    /// Advance the incremental delta baseline on this table (for multi-pass
    /// incremental snapshots after re-arming `Host` dirty-page tracking).
    ///
    /// Clears per-chunk `allocated_since_baseline` markers on all currently
    /// `Present` chunks and sets the default `parent_digest` for the next
    /// [`Self::dump_dirty_delta`] to `baseline_digest`.
    pub fn mark_delta_baseline(&self, baseline_digest: u64) {
        let mut st = self.state.lock().unwrap();
        st.chunk_allocated_since_baseline.fill(false);
        st.last_snapshot_digest = baseline_digest;
    }

    /// Query dirty 4 KiB pages on the built-in `Header` column across all
    /// present chunks via `host().dirty_pages(...)`.
    pub fn header_dirty_pages_for_snapshot(&self) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let _qpin = self.quiescence.pin_for_snapshot();
        let present = self.headers.present_chunk_indices();
        let mut out = Vec::new();
        for chunk_idx in present {
            let mut chunk_dirty = self.query_header_dirty_in_chunk(chunk_idx)?;
            out.append(&mut chunk_dirty);
        }
        Ok(out)
    }

    /// Query dirty 4 KiB pages for the `Header` and every persisted column
    /// across all present chunks via `host().dirty_pages(...)`, together with
    /// the deterministic [`ChunkDirEntry`] directory and per-chunk free-slot
    /// bitmaps.
    ///
    /// [`LockColumn`](crate::LockColumn)s are never queried or included.
    ///
    /// # Soundness
    /// `host().dirty_pages(...)` only passes region IDs / `(region.base, region.len)`
    /// metadata to the host without forming `&T` over `UnsafeCell<T>` in Rust.
    /// Clean regions (`dirty_count == 0`) are never read in Rust; dirty pages
    /// acquire non-blocking shared read locks / ownership claims and return
    /// `Err(PersistError::Busy(_))` or `Err(PersistError::NotQuiesced)` if a
    /// concurrent writer is active.
    pub fn dirty_pages_for_snapshot(&self) -> Result<TableDirtySnapshot, PersistError> {
        let _qpin = self.quiescence.pin_for_snapshot();
        let st = self.state.lock().unwrap();
        let schema = self.schema_descriptor_locked(&st);
        let (chunk_directory, chunk_free_state, _retired_total) =
            self.snapshot_directory_and_free_state_locked(&st, false);

        let present_chunks: Vec<usize> = chunk_directory
            .iter()
            .enumerate()
            .filter_map(|(idx, e)| (e.state == ChunkState::Present).then_some(idx))
            .collect();

        let mut header_dirty_pages = Vec::new();
        for &chunk_idx in &present_chunks {
            let mut pages = self.query_header_dirty_in_chunk(chunk_idx)?;
            header_dirty_pages.append(&mut pages);
        }

        let mut column_dirty_pages = Vec::new();
        for col in &st.columns {
            if !col.descriptor().persisted {
                continue;
            }
            let mut pages = Vec::new();
            for &chunk_idx in &present_chunks {
                let mut cp = col.dirty_pages_in_chunk(chunk_idx)?;
                pages.append(&mut cp);
            }
            column_dirty_pages.push(ColumnDirtyPages {
                descriptor: col.descriptor().clone(),
                pages,
            });
        }

        Ok(TableDirtySnapshot {
            schema,
            chunk_directory,
            chunk_free_state,
            header_dirty_pages,
            column_dirty_pages,
        })
    }

    /// Dump a complete, deterministic, page-aligned binary table snapshot
    /// (`SnapshotImageKind::Full`).
    ///
    /// Call at a stop-the-world safe point after [`Self::flush_for_snapshot`].
    /// Every present chunk of `Header` and every persisted column is stored at
    /// a `page_size`-aligned offset so clones can restore lazily via
    /// [`Self::restore_mapped_base`] (`Host::map_readonly_private`).
    /// [`LockColumn`](crate::LockColumn)s are never written.
    ///
    /// This method is 100% sound to call via `&self` from `#![forbid(unsafe_code)]`
    /// crates even if concurrent writers are active: guarded columns acquire
    /// non-blocking shared read locks (returning [`PersistError::Busy`] if
    /// write-locked) and private columns atomically claim `Parked` rows
    /// (returning [`PersistError::NotQuiesced`] if any live row is `Running` or
    /// `Claimed`).
    pub fn dump_full(&self) -> Result<Vec<u8>, PersistError> {
        let _qpin = self.quiescence.pin_for_snapshot();
        let st = self.state.lock().unwrap();
        let schema = self.schema_descriptor_locked(&st);
        let (chunk_directory, chunk_free_state, retired_total) =
            self.snapshot_directory_and_free_state_locked(&st, true);

        let page_size = host().page_size().max(SNAPSHOT_PAGE_SIZE);
        let hdr_byte_len = self.headers.chunk_byte_len();
        let persisted_cols: Vec<&Arc<dyn ColumnChunkOps>> = st
            .columns
            .iter()
            .filter(|c| c.descriptor().persisted)
            .collect();

        let mut chunks = Vec::new();
        for (chunk_idx, entry) in chunk_directory.iter().enumerate() {
            if entry.state != ChunkState::Present {
                continue;
            }
            let mut header_bytes = vec![0u8; hdr_byte_len];
            self.dump_header_chunk_bytes(chunk_idx, &mut header_bytes);

            let mut column_bytes = Vec::with_capacity(persisted_cols.len());
            for col in &persisted_cols {
                let mut col_buf = vec![0u8; col.chunk_byte_len()];
                col.dump_chunk_bytes(chunk_idx, &mut col_buf)?;
                column_bytes.push(col_buf);
            }
            chunks.push(FullChunkInput {
                chunk_idx,
                header_bytes,
                column_bytes,
                _marker: PhantomData,
            });
        }

        let bytes = encode_full_image(
            u32::try_from(page_size).expect("host page_size exceeds u32::MAX"),
            &schema,
            self.initial_generation,
            retired_total,
            &chunk_directory,
            &chunk_free_state,
            &chunks,
        );
        Ok(bytes)
    }

    /// Dump an incremental / base-relative dirty-page delta image
    /// (`SnapshotImageKind::DirtyDelta`) emitting ONLY chunks/pages reported
    /// dirty by `host().dirty_pages(...)` (plus newly allocated / reallocated
    /// chunks marked [`DeltaChunkMode::ReplaceZeroed`]) and the updated
    /// `ChunkDirectory` + free-slot bitmaps.
    ///
    /// Automatically links `parent_digest` to the base/parent image this table
    /// was restored from (or updated via [`Self::mark_delta_baseline`]).
    pub fn dump_dirty_delta(&self) -> Result<Vec<u8>, PersistError> {
        self.dump_dirty_delta_with_parent(None)
    }

    /// Same as [`Self::dump_dirty_delta`], with an optional explicit
    /// `parent_digest` override (`Some(0)` disables lineage checking on restore).
    pub fn dump_dirty_delta_with_parent(
        &self,
        parent_digest: Option<u64>,
    ) -> Result<Vec<u8>, PersistError> {
        let _qpin = self.quiescence.pin_for_snapshot();
        let st = self.state.lock().unwrap();
        let schema = self.schema_descriptor_locked(&st);
        let (chunk_directory, chunk_free_state, retired_total) =
            self.snapshot_directory_and_free_state_locked(&st, false);

        let page_size = host().page_size().max(SNAPSHOT_PAGE_SIZE);
        let hdr_byte_len = self.headers.chunk_byte_len();
        let persisted_cols: Vec<&Arc<dyn ColumnChunkOps>> = st
            .columns
            .iter()
            .filter(|c| c.descriptor().persisted)
            .collect();

        let mut chunk_deltas = Vec::new();
        for (chunk_idx, entry) in chunk_directory.iter().enumerate() {
            if entry.state != ChunkState::Present {
                continue;
            }
            let allocated_fresh = st
                .chunk_allocated_since_baseline
                .get(chunk_idx)
                .copied()
                .unwrap_or(true);

            if allocated_fresh {
                // Chunk was allocated or released+reallocated since baseline:
                // emit as ReplaceZeroed with every non-zero 4 KiB page so stale
                // base bytes can never survive on restore.
                let mut header_pages = Vec::new();
                for page_off in (0..hdr_byte_len).step_by(SNAPSHOT_PAGE_SIZE) {
                    let mut buf = vec![0u8; SNAPSHOT_PAGE_SIZE];
                    self.dump_header_page_bytes(chunk_idx, page_off, &mut buf);
                    if !is_all_zero(&buf) {
                        header_pages.push(DirtyPageSlice {
                            chunk_idx,
                            page_offset: page_off,
                            bytes: buf,
                        });
                    }
                }
                let mut col_deltas = Vec::new();
                for (col_idx, col) in persisted_cols.iter().enumerate() {
                    let c_len = col.chunk_byte_len();
                    let mut pages = Vec::new();
                    for page_off in (0..c_len).step_by(SNAPSHOT_PAGE_SIZE) {
                        let mut buf = vec![0u8; SNAPSHOT_PAGE_SIZE];
                        col.dump_chunk_page_bytes(chunk_idx, page_off, &mut buf)?;
                        if !is_all_zero(&buf) {
                            pages.push(DirtyPageSlice {
                                chunk_idx,
                                page_offset: page_off,
                                bytes: buf,
                            });
                        }
                    }
                    if !pages.is_empty() {
                        col_deltas.push((col_idx, pages));
                    }
                }
                chunk_deltas.push(DeltaChunkInput {
                    chunk_idx,
                    mode: DeltaChunkMode::ReplaceZeroed,
                    header_pages,
                    col_deltas,
                });
            } else {
                // Chunk descends from base/prior restore: query exact dirty
                // pages through `Host::dirty_pages` and emit nothing if clean!
                let header_pages = self.query_header_dirty_in_chunk(chunk_idx)?;
                let mut col_deltas = Vec::new();
                for (col_idx, col) in persisted_cols.iter().enumerate() {
                    let pages = col.dirty_pages_in_chunk(chunk_idx)?;
                    if !pages.is_empty() {
                        col_deltas.push((col_idx, pages));
                    }
                }
                if !header_pages.is_empty() || !col_deltas.is_empty() {
                    chunk_deltas.push(DeltaChunkInput {
                        chunk_idx,
                        mode: DeltaChunkMode::OverlayExisting,
                        header_pages,
                        col_deltas,
                    });
                }
            }
        }

        let effective_parent = parent_digest.unwrap_or(st.last_snapshot_digest);
        let bytes = encode_delta_image(
            u32::try_from(page_size).expect("host page_size exceeds u32::MAX"),
            effective_parent,
            &schema,
            self.initial_generation,
            retired_total,
            &chunk_directory,
            &chunk_free_state,
            &chunk_deltas,
        );
        Ok(bytes)
    }

    /// Restore a full binary snapshot into this freshly constructed (empty)
    /// table using fresh anonymous `Host::alloc_region` chunks.
    ///
    /// Requires `&mut self` (exclusive ownership of an empty table) and exact
    /// schema match (persisted columns only; lock columns are never part of
    /// schema and always start freshly unlocked). Any error or panic rolls back
    /// all partially attached chunks cleanly.
    pub fn restore_full(&mut self, full_bytes: &[u8]) -> Result<TableSnapshotInfo, PersistError> {
        self.restore_full_with_deltas(full_bytes, &[])
    }

    /// Restore a full binary snapshot followed by zero or more incremental
    /// dirty-page delta layers into fresh anonymous `Host::alloc_region` chunks.
    pub fn restore_full_with_deltas(
        &mut self,
        full_bytes: &[u8],
        deltas: &[&[u8]],
    ) -> Result<TableSnapshotInfo, PersistError> {
        let base_layout = parse_base_layout(full_bytes)?;
        self.restore_internal(
            RestoreSource::FullBytes(full_bytes),
            &base_layout,
            deltas,
            None,
        )
    }

    /// Restore a full binary snapshot (plus optional deltas) into this table,
    /// using `upgrade` to migrate an older schema version into this table's
    /// schema.
    pub fn restore_full_with_upgrade(
        &mut self,
        full_bytes: &[u8],
        deltas: &[&[u8]],
        upgrade: &dyn TableSchemaUpgrade,
    ) -> Result<TableSnapshotInfo, PersistError> {
        let base_layout = parse_base_layout(full_bytes)?;
        self.restore_internal(
            RestoreSource::FullBytes(full_bytes),
            &base_layout,
            deltas,
            Some(upgrade),
        )
    }

    /// Restore lazily from a read-only base source (`source_id`, `base_layout`)
    /// via `Host::map_readonly_private` with optional dirty-page delta layers
    /// overlaid cleanly.
    ///
    /// Untouched base chunks share clean pages across clones with 0 private
    /// bytes; [`LockColumn`](crate::LockColumn)s always receive fresh unlocked
    /// anonymous chunks; clean base `Header` chunks reconstruct per-chunk free
    /// lists directly from validated `chunk_free_state` metadata without
    /// faulting `Header` pages.
    pub fn restore_mapped_base(
        &mut self,
        source_id: u64,
        base_layout: &TableBaseLayout,
        deltas: &[&[u8]],
    ) -> Result<TableSnapshotInfo, PersistError> {
        self.restore_internal(
            RestoreSource::MappedBase { source_id },
            base_layout,
            deltas,
            None,
        )
    }

    /// Same as [`Self::restore_mapped_base`], running a [`TableSchemaUpgrade`]
    /// hook to migrate older schema versions while still zero-copy mapping
    /// unchanged [`ColumnUpgradePlan::DirectFromSource`] columns via
    /// `Host::map_readonly_private`.
    pub fn restore_mapped_base_with_upgrade(
        &mut self,
        source_id: u64,
        base_layout: &TableBaseLayout,
        deltas: &[&[u8]],
        upgrade: &dyn TableSchemaUpgrade,
    ) -> Result<TableSnapshotInfo, PersistError> {
        self.restore_internal(
            RestoreSource::MappedBase { source_id },
            base_layout,
            deltas,
            Some(upgrade),
        )
    }

    // -----------------------------------------------------------------------
    // Internal persistence helpers
    // -----------------------------------------------------------------------

    fn dump_header_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) {
        dst.fill(0);
        let base = self.headers.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        for slot in 0..self.chunk_len as usize {
            // SAFETY: Present chunk holds `chunk_len` initialized `Header`s.
            let g = unsafe { (*base.add(slot)).generation.load(Ordering::Acquire) };
            let off = slot * 4;
            dst[off..off + 4].copy_from_slice(&g.to_le_bytes());
        }
    }

    fn dump_header_page_bytes(&self, chunk_idx: usize, page_offset: usize, dst: &mut [u8]) {
        dst.fill(0);
        let base = self.headers.chunk_ptr(chunk_idx);
        if base.is_null() {
            return;
        }
        let first_slot = page_offset / 4;
        if first_slot >= self.chunk_len as usize {
            return;
        }
        let slots_in_page = dst.len() / 4;
        let last_slot = (first_slot + slots_in_page).min(self.chunk_len as usize);
        for slot in first_slot..last_slot {
            // SAFETY: Present chunk holds `chunk_len` initialized `Header`s.
            let g = unsafe { (*base.add(slot)).generation.load(Ordering::Acquire) };
            let rel = (slot - first_slot) * 4;
            dst[rel..rel + 4].copy_from_slice(&g.to_le_bytes());
        }
    }

    fn query_header_dirty_in_chunk(
        &self,
        chunk_idx: usize,
    ) -> Result<Vec<DirtyPageSlice>, PersistError> {
        let Some((region, page_offset)) = self.headers.chunk_region_with_offset(chunk_idx) else {
            return Ok(Vec::new());
        };
        query_region_dirty_pages(region, page_offset, chunk_idx, |page_off, dst| {
            self.dump_header_page_bytes(chunk_idx, page_off, dst);
            Ok(())
        })
    }

    pub(super) fn overlay_staged_header_page(
        &self,
        staged: &mut StagedChunk,
        page_offset: usize,
        page_bytes: &[u8],
    ) -> Result<(), PersistError> {
        let region = staged.region();
        let page_end = page_offset
            .checked_add(page_bytes.len())
            .ok_or(PersistError::CorruptImage("header overlay offset overflow"))?;
        if page_end > region.len
            || !page_offset.is_multiple_of(4)
            || !page_bytes.len().is_multiple_of(4)
        {
            return Err(PersistError::CorruptImage(
                "header overlay page out of bounds or unaligned",
            ));
        }
        let base = region.base as *mut Header;
        debug_assert!(!base.is_null());
        let first_slot = page_offset / 4;
        let last_slot = (first_slot + page_bytes.len() / 4).min(self.chunk_len as usize);
        for slot in first_slot..last_slot {
            let rel = (slot - first_slot) * 4;
            let val = u32::from_le_bytes([
                page_bytes[rel],
                page_bytes[rel + 1],
                page_bytes[rel + 2],
                page_bytes[rel + 3],
            ]);
            if val == u32::MAX {
                return Err(PersistError::CorruptImage(
                    "header delta contains forbidden generation u32::MAX",
                ));
            }
            // SAFETY: `staged` is privately owned (not yet published into
            // `self.headers`) and holds `chunk_len` initialized `Header`s.
            unsafe {
                (*base.add(slot)).generation.store(val, Ordering::Relaxed);
            }
        }
        Ok(())
    }

    pub(super) fn snapshot_directory_and_free_state_locked(
        &self,
        st: &TableAllocState,
        normalize_dirty_false: bool,
    ) -> (Vec<ChunkDirEntry>, Vec<ChunkFreeState>, u64) {
        let chunk_len = self.chunk_len as usize;
        let bitmap_words = chunk_len.div_ceil(64);
        let mut dir = Vec::with_capacity(st.chunks.len());
        let mut free_states = Vec::new();
        let mut retired_total: u64 = 0;

        for (chunk_idx, entry) in st.chunks.iter().enumerate() {
            match entry.state {
                ChunkState::Present => {
                    let base = self.headers.chunk_ptr(chunk_idx);
                    let mut live_count = 0u32;
                    let mut retired_count = 0u32;
                    let mut free_count = 0u32;
                    let mut free_bitmap = vec![0u64; bitmap_words];

                    if !base.is_null() {
                        for slot in 0..chunk_len {
                            // SAFETY: Present chunk holds `chunk_len` initialized `Header`s.
                            // Read-only Acquire load preserves clean `MAP_PRIVATE` pages.
                            let g = unsafe { (*base.add(slot)).generation.load(Ordering::Acquire) };
                            if (g & 1) == 1 {
                                live_count += 1;
                            } else if g >= RETIRED_GEN {
                                retired_count += 1;
                            } else {
                                free_count += 1;
                                free_bitmap[slot / 64] |= 1u64 << (slot % 64);
                            }
                        }
                    }

                    retired_total += retired_count as u64;
                    dir.push(ChunkDirEntry {
                        state: ChunkState::Present,
                        gen_floor: entry.gen_floor,
                        live_count,
                        retired_count,
                        dirty: if normalize_dirty_false {
                            false
                        } else {
                            entry.dirty
                        },
                    });
                    free_states.push(ChunkFreeState {
                        chunk_idx,
                        live_count,
                        retired_count,
                        free_count,
                        free_bitmap,
                    });
                }
                ChunkState::Releasing => {
                    let state = if entry.gen_floor >= RETIRED_GEN
                        || entry.retired_count == self.chunk_len
                    {
                        ChunkState::Retired
                    } else {
                        ChunkState::Absent
                    };
                    if state == ChunkState::Retired {
                        retired_total += entry.retired_count as u64;
                    }
                    dir.push(ChunkDirEntry {
                        state,
                        gen_floor: entry.gen_floor,
                        live_count: 0,
                        retired_count: if state == ChunkState::Retired {
                            entry.retired_count
                        } else {
                            0
                        },
                        dirty: false,
                    });
                }
                ChunkState::Retired => {
                    retired_total += entry.retired_count as u64;
                    dir.push(ChunkDirEntry {
                        state: ChunkState::Retired,
                        gen_floor: entry.gen_floor,
                        live_count: 0,
                        retired_count: entry.retired_count,
                        dirty: false,
                    });
                }
                ChunkState::Absent => {
                    dir.push(ChunkDirEntry {
                        state: ChunkState::Absent,
                        gen_floor: entry.gen_floor,
                        live_count: 0,
                        retired_count: 0,
                        dirty: false,
                    });
                }
            }
        }

        (dir, free_states, retired_total)
    }

    pub(super) fn is_freshly_empty_exclusive(&mut self) -> bool {
        if self.headers.present_chunk_count() > 0 || self.headers.allocated_bytes() > 0 {
            return false;
        }
        {
            let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            if !st.chunks.is_empty()
                || !st.pending_releases.is_empty()
                || st.restored_live_base != 0
                || st.retired_total != 0
                || st.columns.iter().any(|c| c.allocated_bytes() > 0)
            {
                return false;
            }
        }
        for mag_cell in &mut self.mags {
            let mag = mag_cell.get_mut().unwrap_or_else(|e| e.into_inner());
            if !mag.free.is_empty() || !mag.limbo.is_empty() || mag.live_delta != 0 {
                return false;
            }
        }
        true
    }
}
