use core::ptr;
use core::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::{HostError, ObjectKind, host};

use crate::quiescence::RegisteredThread;
use crate::storage::{ChunkBacking, DIRECT_CHUNKS, MAX_CHUNKS, RegionGuard};

use super::config::{ChunkDirEntry, ChunkState, ColumnChunkOps, Header, RETIRED_GEN};
use super::core::Table;

pub(super) const MAG_BATCH: usize = 64;
pub(super) const MAG_CAP: usize = 256;
pub(super) const LIMBO_DRAIN_THRESHOLD: usize = 64;

pub(super) struct ThreadMag {
    /// Ready-to-allocate free slot indices (guaranteed past quiescence and
    /// strictly `< RETIRED_GEN`).
    pub(super) free: Vec<u32>,
    /// Freed `(slot_index, retire_epoch)` waiting for `safe_epoch >= retire_epoch`.
    pub(super) limbo: Vec<(u32, u64)>,
    /// Number of frees accumulated since the last limbo drain attempt,
    /// preventing O(N^2) drain storms when another thread temporarily holds an
    /// older epoch.
    pub(super) frees_since_drain: usize,
    /// Signed local delta of published minus freed live rows (summed across
    /// magazines on `stats()`).
    pub(super) live_delta: i64,
}

impl ThreadMag {
    pub(super) fn new() -> Self {
        Self {
            free: Vec::new(),
            limbo: Vec::new(),
            frees_since_drain: 0,
            live_delta: 0,
        }
    }
}

pub(super) struct PendingChunkRelease {
    pub(super) chunk_idx: usize,
    pub(super) retire_epoch: u64,
    pub(super) _regions: Vec<ChunkBacking>,
}

pub(super) struct ColumnSnapshot(pub(super) Box<[Arc<dyn ColumnChunkOps>]>);

pub(super) struct TableAllocState {
    pub(super) chunks: Vec<ChunkDirEntry>,
    /// Per-chunk free slot lists (indices currently in global chunk pool).
    pub(super) chunk_free: Vec<Vec<u32>>,
    /// Per-chunk count of slots checked out of `chunk_free` (live, in a draft,
    /// in a magazine's `free`, or in a magazine's `limbo`). A chunk is empty
    /// iff `chunk_in_flight[c] == 0`.
    pub(super) chunk_in_flight: Vec<u32>,
    /// Per-chunk flag set to `true` when the chunk was freshly allocated via
    /// `Host::alloc_region` since the last snapshot/restore baseline (so
    /// `dump_dirty_delta` emits `DeltaChunkMode::ReplaceZeroed` and prevents
    /// stale base bytes from ever leaking across chunk release + reuse).
    pub(super) chunk_allocated_since_baseline: Vec<bool>,
    /// Attached columns synchronized with this table's chunks.
    pub(super) columns: Vec<Arc<dyn ColumnChunkOps>>,
    /// Next auto-assigned ID for persisted columns (starts at 1; 0 is Header).
    pub(super) next_persisted_col_id: u32,
    /// Next auto-assigned ID for non-persisted lock columns (independent from
    /// persisted columns so adding/removing locks never alters schema IDs).
    pub(super) next_lock_col_id: u32,
    /// Digest of the base or last applied snapshot (used as default
    /// `parent_digest` for `dump_dirty_delta`).
    pub(super) last_snapshot_digest: u64,
    /// Retired read-only snapshots of `columns` kept alive until `Table::drop`
    /// so lock-free readers of `columns_snapshot` never race with deallocation.
    pub(super) retired_column_snapshots: Vec<*mut ColumnSnapshot>,
    /// Detached chunk `HostRegion`s awaiting quiescence before `release_region`.
    pub(super) pending_releases: Vec<PendingChunkRelease>,
    /// Live rows restored directly from read-only private base mappings.
    pub(super) restored_live_base: i64,
    pub(super) retired_total: usize,
}

impl<K: ObjectKind> Table<K> {
    // -----------------------------------------------------------------------
    // Internal allocation, magazine refill, limbo draining, chunk release
    // -----------------------------------------------------------------------

    pub(super) fn pop_free_slot(
        &self,
        thread: &RegisteredThread,
    ) -> Result<(u32, usize), HostError> {
        let mag_idx = thread.slot_id() & self.mag_mask;

        // Fast path: pop from this thread's magazine without touching global state.
        {
            let mut mag = self.mags[mag_idx].lock().unwrap();
            if let Some(idx) = mag.free.pop() {
                mag.live_delta += 1;
                return Ok((idx, mag_idx));
            }
        }

        // Try draining ready limbo items in this magazine first (checking
        // current `safe_epoch` before touching the global coordinator).
        let remaining = self.drain_magazine_limbo(mag_idx, false);
        {
            let mut mag = self.mags[mag_idx].lock().unwrap();
            if let Some(idx) = mag.free.pop() {
                mag.live_delta += 1;
                return Ok((idx, mag_idx));
            }
        }
        if remaining > 0 {
            let _ = self.quiescence.try_advance();
            let _ = self.drain_magazine_limbo(mag_idx, false);
            let mut mag = self.mags[mag_idx].lock().unwrap();
            if let Some(idx) = mag.free.pop() {
                mag.live_delta += 1;
                return Ok((idx, mag_idx));
            }
        }

        // Slow path: refill a batch from the global chunk pool (or allocate a
        // fresh chunk via `Host`).
        let mut batch = Vec::with_capacity(MAG_BATCH);
        self.refill_batch(&mut batch)?;
        let first = batch.pop().expect("refill_batch always returns >= 1 slot");

        {
            let mut mag = self.mags[mag_idx].lock().unwrap();
            mag.live_delta += 1;
            mag.free.extend(batch);
        }
        Ok((first, mag_idx))
    }

    pub(super) fn refill_batch(&self, out: &mut Vec<u32>) -> Result<(), HostError> {
        let mut st = self.state.lock().unwrap();

        // First reap any previously detached chunks whose epoch passed.
        self.reap_pending_chunk_releases_locked(&mut st);

        // Prefer already-dirty Present chunks with free slots so clean base
        // image chunks stay shared across clones.
        let pick_chunk = |st: &TableAllocState, prefer_dirty: bool| -> Option<usize> {
            st.chunks.iter().enumerate().position(|(i, e)| {
                e.state == ChunkState::Present
                    && e.dirty == prefer_dirty
                    && !st.chunk_free[i].is_empty()
            })
        };

        let chosen = pick_chunk(&st, true).or_else(|| pick_chunk(&st, false));
        let chunk_idx = match chosen {
            Some(c) => c,
            None => self.allocate_new_chunk_locked(&mut st)?,
        };

        st.chunks[chunk_idx].dirty = true;
        let free_list = &mut st.chunk_free[chunk_idx];
        let take = free_list.len().min(MAG_BATCH);
        let split_at = free_list.len() - take;
        out.extend(free_list.drain(split_at..));
        st.chunk_in_flight[chunk_idx] += take as u32;
        Ok(())
    }

    pub(super) fn allocate_new_chunk_locked(
        &self,
        st: &mut TableAllocState,
    ) -> Result<usize, HostError> {
        // Reuse an Absent chunk index if one has gen_floor < RETIRED_GEN,
        // otherwise append a fresh chunk index.
        let chunk_idx = if let Some(idx) = st
            .chunks
            .iter()
            .position(|e| e.state == ChunkState::Absent && e.gen_floor < RETIRED_GEN)
        {
            idx
        } else {
            let idx = st.chunks.len();
            assert!(idx < MAX_CHUNKS, "Table exceeded MAX_CHUNKS ({MAX_CHUNKS})");
            st.chunks.push(ChunkDirEntry {
                state: ChunkState::Absent,
                gen_floor: self.initial_generation,
                live_count: 0,
                retired_count: 0,
                dirty: true,
            });
            st.chunk_free.push(Vec::new());
            st.chunk_in_flight.push(0);
            st.chunk_allocated_since_baseline.push(true);
            idx
        };

        let gen_floor = st.chunks[chunk_idx].gen_floor;
        debug_assert!((gen_floor & 1) == 0 && gen_floor < RETIRED_GEN);

        // Pack the header chunk and all currently registered column chunks into
        // ONE contiguous page-aligned `Host::alloc_region` slab. Each column
        // still occupies its own independent 4 KiB pages (preserving per-column
        // cache-line isolation, CoW granularity, and `dirty_pages` offsets),
        // while reducing `mmap`/`madvise`/`munmap` syscalls from (1 + N_cols)
        // to 1 per chunk.
        let hdr_len = self.headers.chunk_byte_len();
        let mut total_len = hdr_len;
        let mut col_slices: Vec<(usize, usize)> = Vec::with_capacity(st.columns.len());
        for col in &st.columns {
            let len = col.chunk_byte_len();
            let offset = total_len;
            total_len = total_len.checked_add(len).ok_or(HostError::OutOfMemory)?;
            col_slices.push((offset, len));
        }

        let slab_region = host().alloc_region(total_len)?;
        let slab = Arc::new(RegionGuard::new(slab_region));

        // Attach backing memory in all registered columns BEFORE publishing the
        // header chunk so any resolved handle always sees present column chunks.
        for (i, (col, &(offset, len))) in st.columns.iter().zip(&col_slices).enumerate() {
            if let Err(err) = col.attach_slab_chunk(chunk_idx, Arc::clone(&slab), offset, len) {
                for prev in &st.columns[..i] {
                    let _ = prev.detach_chunk(chunk_idx);
                }
                return Err(err);
            }
        }

        // Attach the header chunk at byte offset 0 of the slab. A zero
        // `gen_floor` matches the zero-filled region; a reused chunk index
        // writes its raised floor.
        let hdr_res = if gen_floor == 0 {
            // SAFETY: a `Header` is one `AtomicU32` generation; zero is generation 0.
            unsafe {
                self.headers
                    .attach_slab_zeroed_chunk(chunk_idx, Arc::clone(&slab), 0, hdr_len)
            }
        } else {
            self.headers.attach_slab_chunk_with(
                chunk_idx,
                Arc::clone(&slab),
                0,
                hdr_len,
                |hdr_ptr, _| {
                    // SAFETY: `hdr_ptr` points to freshly allocated unshared memory.
                    unsafe {
                        ptr::write(
                            hdr_ptr,
                            Header {
                                generation: AtomicU32::new(gen_floor),
                            },
                        );
                    }
                },
            )
        };
        if let Err(err) = hdr_res {
            for col in &st.columns {
                let _ = col.detach_chunk(chunk_idx);
            }
            return Err(err);
        }
        drop(slab);

        if chunk_idx < DIRECT_CHUNKS {
            if gen_floor == 0 && host().alloc_region_zero_filled() {
                self.fresh_zero_direct
                    .fetch_or(1u32 << chunk_idx, Ordering::Release);
            } else {
                self.fresh_zero_direct
                    .fetch_and(!(1u32 << chunk_idx), Ordering::Release);
            }
        }

        let base_row = (chunk_idx as u32) << self.chunk_shift;
        let free_list = &mut st.chunk_free[chunk_idx];
        free_list.clear();
        free_list.reserve(self.chunk_len as usize);
        // Push in reverse so low indices allocate first (0, 1, 2, ...).
        for offset in (0..self.chunk_len).rev() {
            free_list.push(base_row + offset);
        }

        st.chunks[chunk_idx].state = ChunkState::Present;
        st.chunks[chunk_idx].live_count = 0;
        st.chunks[chunk_idx].retired_count = 0;
        st.chunks[chunk_idx].dirty = true;
        st.chunk_allocated_since_baseline[chunk_idx] = true;
        Ok(chunk_idx)
    }

    pub(super) fn drain_magazine_limbo(&self, mag_idx: usize, flush_all_free: bool) -> usize {
        let safe = self.quiescence.safe_epoch();
        let mut to_return_global: Vec<u32> = Vec::new();
        let mut newly_retired_chunks: Vec<usize> = Vec::new();

        let remaining_limbo = {
            let mut mag = self.mags[mag_idx].lock().unwrap();
            let mut i = 0;
            while i < mag.limbo.len() {
                let (idx, retire_ep) = mag.limbo[i];
                if retire_ep <= safe {
                    mag.limbo.swap_remove(i);
                    let (chunk_idx, slot_in_chunk) = self.split_index(idx);
                    // Check whether this slot saturated to RETIRED_GEN.
                    let cur_gen = self
                        .headers
                        .slot_ptr_split(chunk_idx, slot_in_chunk)
                        .map(|p| {
                            // SAFETY: Chunk is present while slots are in limbo.
                            unsafe { (*p).generation.load(Ordering::Acquire) }
                        })
                        .unwrap_or(RETIRED_GEN);

                    if cur_gen >= RETIRED_GEN {
                        // Permanently retire slot — NEVER push back to free list!
                        newly_retired_chunks.push(chunk_idx);
                    } else if !flush_all_free && mag.free.len() < MAG_CAP {
                        mag.free.push(idx);
                    } else {
                        to_return_global.push(idx);
                    }
                } else {
                    i += 1;
                }
            }

            if flush_all_free {
                to_return_global.append(&mut mag.free);
            }
            mag.limbo.len()
        };

        if newly_retired_chunks.is_empty() && to_return_global.is_empty() {
            return remaining_limbo;
        }

        let mut st = self.state.lock().unwrap();
        let mut candidate_empty: Vec<usize> = Vec::new();

        for chunk_idx in newly_retired_chunks {
            if chunk_idx < st.chunks.len() {
                st.chunks[chunk_idx].retired_count += 1;
                st.retired_total += 1;
                st.chunk_in_flight[chunk_idx] = st.chunk_in_flight[chunk_idx].saturating_sub(1);
                if self.release_empty_chunks && st.chunk_in_flight[chunk_idx] == 0 {
                    candidate_empty.push(chunk_idx);
                }
            }
        }

        for idx in to_return_global {
            let (chunk_idx, _) = self.split_index(idx);
            if chunk_idx < st.chunks.len() && st.chunks[chunk_idx].state == ChunkState::Present {
                st.chunk_free[chunk_idx].push(idx);
                st.chunks[chunk_idx].dirty = true;
                st.chunk_in_flight[chunk_idx] = st.chunk_in_flight[chunk_idx].saturating_sub(1);
                if self.release_empty_chunks && st.chunk_in_flight[chunk_idx] == 0 {
                    candidate_empty.push(chunk_idx);
                }
            }
        }

        candidate_empty.sort_unstable();
        candidate_empty.dedup();
        for chunk_idx in candidate_empty {
            self.try_detach_empty_chunk_locked(&mut st, chunk_idx);
        }

        self.reap_pending_chunk_releases_locked(&mut st);
        remaining_limbo
    }

    pub(super) fn try_detach_empty_chunk_locked(&self, st: &mut TableAllocState, chunk_idx: usize) {
        if st.chunks[chunk_idx].state != ChunkState::Present || st.chunk_in_flight[chunk_idx] != 0 {
            return;
        }
        // Compute max generation across all headers in this chunk so gen_floor
        // stays strictly >= every generation ever issued here.
        let mut max_gen = st.chunks[chunk_idx].gen_floor;
        if let Some(base) = self.headers.slot_ptr_split(chunk_idx, 0) {
            for slot in 0..self.chunk_len {
                // SAFETY: Chunk is Present and holds `chunk_len` initialized `Header`s.
                let g = unsafe {
                    (*base.add(slot as usize))
                        .generation
                        .load(Ordering::Acquire)
                };
                debug_assert!(
                    (g & 1) == 0,
                    "empty chunk still has live slot generation {g}"
                );
                if g > max_gen {
                    max_gen = g;
                }
            }
        }
        st.chunks[chunk_idx].gen_floor = max_gen;
        st.chunks[chunk_idx].live_count = 0;
        st.chunks[chunk_idx].state = ChunkState::Releasing;
        st.chunk_free[chunk_idx].clear();

        if chunk_idx < DIRECT_CHUNKS {
            self.fresh_zero_direct
                .fetch_and(!(1u32 << chunk_idx), Ordering::Release);
        }

        let mut regions = Vec::with_capacity(1 + st.columns.len());
        if let Some(hdr_reg) = self.headers.detach_chunk(chunk_idx) {
            regions.push(hdr_reg);
        }
        for col in &st.columns {
            if let Some(reg) = col.detach_chunk(chunk_idx) {
                regions.push(reg);
            }
        }

        let retire_epoch = self.quiescence.capture_retire_epoch();
        st.pending_releases.push(PendingChunkRelease {
            chunk_idx,
            retire_epoch,
            _regions: regions,
        });
    }

    pub(super) fn reap_pending_chunk_releases(&self) {
        let mut st = self.state.lock().unwrap();
        self.reap_pending_chunk_releases_locked(&mut st);
    }

    pub(super) fn reap_pending_chunk_releases_locked(&self, st: &mut TableAllocState) {
        let safe = self.quiescence.safe_epoch();
        let mut i = 0;
        while i < st.pending_releases.len() {
            if st.pending_releases[i].retire_epoch <= safe {
                let rel = st.pending_releases.swap_remove(i);
                let chunk_idx = rel.chunk_idx;
                // Dropping `rel.regions` releases standalone owned regions and
                // drops shared slab `Arc<RegionGuard>` handles (releasing each
                // slab's underlying `HostRegion` once).
                drop(rel);
                let entry = &mut st.chunks[chunk_idx];
                if entry.gen_floor >= RETIRED_GEN || entry.retired_count == self.chunk_len {
                    entry.state = ChunkState::Retired;
                } else {
                    entry.state = ChunkState::Absent;
                }
            } else {
                i += 1;
            }
        }
    }

    pub(super) fn abort_draft_slot(&self, mag_idx: usize, index: u32) {
        let (chunk_idx, slot_in_chunk) = self.split_index(index);
        // Re-zero columns on draft abort so an aborted never-published slot
        // (`cur_even == 0`) cannot leave dirty bytes for the next `alloc_draft`.
        let cols_ptr = self.columns_snapshot.load(Ordering::Acquire);
        // SAFETY: `cols_ptr` points to an immutable `ColumnSnapshot` kept alive
        // until `Table::drop`.
        let cols = unsafe { &(*cols_ptr).0 };
        for col in cols.iter() {
            col.init_slot_zero(chunk_idx, slot_in_chunk);
        }
        let mut mag = self.mags[mag_idx].lock().unwrap_or_else(|e| e.into_inner());
        mag.live_delta -= 1;
        mag.free.push(index);
    }
}
