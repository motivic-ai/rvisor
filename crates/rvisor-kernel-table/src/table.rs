//! Generation-header [`Table<K>`], [`ChunkDirectory`], [`TableSet`], per-thread
//! allocation magazines, limbo reclamation, and snapshot safe-point flush.
//!
//! # Invariants
//! - [`Header`] holds **generation ONLY** (`AtomicU32`, 4 bytes). Locks,
//!   sequence counters, and pin counts live in separate columns so adjacent
//!   rows never false-share header pages and read-only paths never dirty
//!   header pages on privately mapped clones.
//! - **Odd generation = live; even generation = free.**
//! - **Saturation retirement:** `MAX_LIVE_GEN = u32::MAX - 2` (`0xFFFF_FFFD`).
//!   Freeing a row at `MAX_LIVE_GEN` bumps it to `RETIRED_GEN = u32::MAX - 1`
//!   (`0xFFFF_FFFE`, even) and permanently retires the slot so a stale handle
//!   can never resolve to a newly allocated row.
//! - **Scalable hot path:** Allocation and free run entirely out of per-thread
//!   magazines with a lock-free `AtomicPtr` column list snapshot — zero global
//!   mutex contention across threads on steady-state allocate/free.
//! - **Chunk directory & base-image reuse:** Releasing an empty chunk records
//!   `gen_floor >= max(header[i])` in the chunk directory and detaches the
//!   chunk's `HostRegion`s to be freed after quiescence. Re-allocating the
//!   chunk initializes all headers to `gen_floor`, and every slot allocation
//!   initializes every registered column cleanly (never exposing stale base
//!   bytes restored by `MADV_DONTNEED` on private mappings).

use core::marker::PhantomData;
use core::ptr;
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use rvisor_kernel_core::{HostError, HostRegion, ObjectKind, host};

use crate::handle::Handle;
use crate::plain::CachePadded;
use crate::quiescence::{OnlinePin, QuiescenceDomain, RegisteredThread};
use crate::storage::{ChunkedArray, MAX_CHUNKS};

/// Maximum live (odd) generation a slot may ever hold (`0xFFFF_FFFD`).
pub const MAX_LIVE_GEN: u32 = u32::MAX - 2;

/// Permanent saturation retirement generation (`0xFFFF_FFFE`, even).
///
/// Once a slot reaches `RETIRED_GEN`, it is dead (`even`) and is never
/// reallocated again.
pub const RETIRED_GEN: u32 = u32::MAX - 1;

/// Per-row generation header (`4` bytes, `#[repr(C)]`).
///
/// Holds **ONLY** `generation: AtomicU32` — never locks, sequence counters, or
/// reference counts.
#[repr(C)]
#[derive(Debug)]
pub struct Header {
    pub generation: AtomicU32,
}

const _: () = {
    assert!(core::mem::size_of::<Header>() == 4);
    assert!(core::mem::align_of::<Header>() == 4);
};

/// Unique identifier for a [`TableSet`] (e.g., the core kernel table set or a
/// mounted filesystem instance's local table set).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct TableSetId(u64);

/// Unique identifier for a [`Table<K>`] within the process.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct TableId(u64);

static NEXT_TABLE_SET_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_TABLE_ID: AtomicU64 = AtomicU64::new(1);

impl TableSetId {
    #[inline]
    pub fn next() -> Self {
        Self(NEXT_TABLE_SET_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

impl TableId {
    #[inline]
    pub fn next() -> Self {
        Self(NEXT_TABLE_ID.fetch_add(1, Ordering::Relaxed))
    }

    #[inline]
    pub const fn raw(self) -> u64 {
        self.0
    }
}

/// Lifecycle state of a chunk in the [`ChunkDirectory`].
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ChunkState {
    /// Never allocated, or released back to [`Host`] after quiescence.
    Absent = 0,
    /// Currently backed by [`HostRegion`]s and addressable.
    Present = 1,
    /// Detached from lock-free spines; waiting for quiescence before calling
    /// `Host::release_region`.
    Releasing = 2,
    /// All slots reached saturation retirement; backing memory released and
    /// chunk index will never be reused.
    Retired = 3,
}

/// Persistent chunk-directory entry saved with every snapshot.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct ChunkDirEntry {
    pub state: ChunkState,
    /// Even generation floor >= every generation ever issued in this chunk.
    pub gen_floor: u32,
    /// Live rows in this chunk (exact after magazine/limbo flush).
    pub live_count: u32,
    /// Permanently retired slots in this chunk.
    pub retired_count: u32,
    /// Whether this chunk has been written by this sandbox/clone (allocator
    /// prefers already-dirty chunks so base-image chunks stay shared).
    pub dirty: bool,
}

/// Configuration for creating a [`Table<K>`].
#[derive(Copy, Clone, Debug)]
pub struct TableConfig {
    /// `log2(slots_per_chunk)`. Default `10` (`1024` slots/chunk -> 1 exact
    /// 4 KiB page per Header chunk on Linux).
    pub chunk_shift: u32,
    /// Initial even generation floor for fresh chunks (default `0`).
    /// Must be even and `<= RETIRED_GEN`.
    pub initial_generation: u32,
    /// Number of per-thread magazine shards (power of two; default `64`).
    pub magazine_shards: usize,
    /// Whether empty chunks are automatically detached and released back to
    /// [`Host`] once all their slots are free and quiescent.
    pub release_empty_chunks: bool,
}

impl Default for TableConfig {
    fn default() -> Self {
        Self {
            chunk_shift: 10,
            initial_generation: 0,
            magazine_shards: 64,
            release_empty_chunks: true,
        }
    }
}

impl TableConfig {
    /// Compact configuration suitable for small tables (e.g., per-mount or
    /// tests) with 256 slots/chunk and 16 magazine shards.
    pub fn small() -> Self {
        Self {
            chunk_shift: 8,
            initial_generation: 0,
            magazine_shards: 16,
            release_empty_chunks: true,
        }
    }
}

/// Internal hook allowing [`Table<K>`] to keep all attached columns synchronized
/// across chunk allocation, slot zero-initialization on reuse, and empty-chunk
/// detachment/release.
pub(crate) trait ColumnChunkOps: Send + Sync {
    /// Allocate chunk `chunk_idx` via [`Host`] and initialize all slots cleanly.
    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError>;

    /// Detach chunk `chunk_idx` from the column spine and return its
    /// [`HostRegion`] for post-quiescence release.
    fn detach_chunk(&self, chunk_idx: usize) -> Option<HostRegion>;

    /// Initialize slot `(chunk_idx, slot_in_chunk)` cleanly to zero on slot
    /// allocation/reuse (never exposing stale or base-image bytes; for atomic
    /// columns, uses atomic stores through `&` without forming `&mut`).
    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize);

    /// Total bytes currently held from [`Host`] by this column.
    fn allocated_bytes(&self) -> usize;
}

const MAG_BATCH: usize = 64;
const MAG_CAP: usize = 256;
const LIMBO_DRAIN_THRESHOLD: usize = 64;

struct ThreadMag {
    /// Ready-to-allocate free slot indices (guaranteed past quiescence and
    /// strictly `< RETIRED_GEN`).
    free: Vec<u32>,
    /// Freed `(slot_index, retire_epoch)` waiting for `safe_epoch >= retire_epoch`.
    limbo: Vec<(u32, u64)>,
    /// Number of frees accumulated since the last limbo drain attempt,
    /// preventing O(N^2) drain storms when another thread temporarily holds an
    /// older epoch.
    frees_since_drain: usize,
    /// Signed local delta of published minus freed live rows (summed across
    /// magazines on `stats()`).
    live_delta: i64,
}

impl ThreadMag {
    fn new() -> Self {
        Self {
            free: Vec::new(),
            limbo: Vec::new(),
            frees_since_drain: 0,
            live_delta: 0,
        }
    }
}

struct PendingChunkRelease {
    chunk_idx: usize,
    retire_epoch: u64,
    regions: Vec<HostRegion>,
}

struct ColumnSnapshot(Box<[Arc<dyn ColumnChunkOps>]>);

struct TableAllocState {
    chunks: Vec<ChunkDirEntry>,
    /// Per-chunk free slot lists (indices currently in global chunk pool).
    chunk_free: Vec<Vec<u32>>,
    /// Per-chunk count of slots checked out of `chunk_free` (live, in a draft,
    /// in a magazine's `free`, or in a magazine's `limbo`). A chunk is empty
    /// iff `chunk_in_flight[c] == 0`.
    chunk_in_flight: Vec<u32>,
    /// Attached columns synchronized with this table's chunks.
    columns: Vec<Arc<dyn ColumnChunkOps>>,
    /// Retired read-only snapshots of `columns` kept alive until `Table::drop`
    /// so lock-free readers of `columns_snapshot` never race with deallocation.
    retired_column_snapshots: Vec<*mut ColumnSnapshot>,
    /// Detached chunk `HostRegion`s awaiting quiescence before `release_region`.
    pending_releases: Vec<PendingChunkRelease>,
    /// Live rows restored directly from read-only private base mappings.
    restored_live_base: i64,
    retired_total: usize,
}

/// Snapshot statistics for diagnostics, footprint measurement, and tests.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct TableStats {
    pub live_rows: usize,
    pub retired_rows: usize,
    pub present_chunks: usize,
    pub releasing_chunks: usize,
    pub retired_chunks: usize,
    pub directory_entries: usize,
    pub header_bytes: usize,
    pub column_bytes: usize,
}

/// Scoped collection of tables sharing a [`QuiescenceDomain`] and
/// [`TableSetId`] (e.g., the core kernel or an individual mounted filesystem).
pub struct TableSet {
    id: TableSetId,
    quiescence: Arc<QuiescenceDomain>,
}

impl TableSet {
    /// Create a new [`TableSet`] backed by `quiescence`.
    pub fn new(quiescence: Arc<QuiescenceDomain>) -> Self {
        Self {
            id: TableSetId::next(),
            quiescence,
        }
    }

    #[inline]
    pub fn id(&self) -> TableSetId {
        self.id
    }

    #[inline]
    pub fn quiescence(&self) -> &Arc<QuiescenceDomain> {
        &self.quiescence
    }

    /// Create a new [`Table<K>`] scoped to this [`TableSet`].
    pub fn create_table<K: ObjectKind>(&self, config: TableConfig) -> Table<K> {
        Table::with_set(self.id, Arc::clone(&self.quiescence), config)
    }
}

/// Generation-header table for objects of kind `K`.
///
/// Owns the generation-only [`Header`] chunks, the chunk directory, per-chunk
/// free lists, per-thread allocation magazines, and limbo reclamation lists.
/// Data and lock columns are attached via `add_*_column` methods (see
/// [`column`](crate::column)).
pub struct Table<K: ObjectKind> {
    table_set_id: TableSetId,
    table_id: TableId,
    quiescence: Arc<QuiescenceDomain>,
    chunk_shift: u32,
    chunk_len: u32,
    chunk_mask: u32,
    initial_generation: u32,
    release_empty_chunks: bool,
    headers: ChunkedArray<Header>,
    /// Lock-free snapshot of registered columns for hot-path `alloc_draft`.
    columns_snapshot: AtomicPtr<ColumnSnapshot>,
    state: Mutex<TableAllocState>,
    mag_mask: usize,
    mags: Box<[CachePadded<Mutex<ThreadMag>>]>,
    _kind: PhantomData<fn() -> K>,
}

// SAFETY: `columns_snapshot` points to an immutable `ColumnSlice` owned by
// `Table` until `Drop` (all column ops are `Send + Sync`).
unsafe impl<K: ObjectKind> Send for Table<K> {}
unsafe impl<K: ObjectKind> Sync for Table<K> {}

impl<K: ObjectKind> Table<K> {
    /// Create a standalone [`Table<K>`] with its own fresh [`TableSetId`].
    pub fn new(quiescence: Arc<QuiescenceDomain>, config: TableConfig) -> Self {
        Self::with_set(TableSetId::next(), quiescence, config)
    }

    /// Create a [`Table<K>`] scoped to `table_set_id`.
    pub fn with_set(
        table_set_id: TableSetId,
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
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
        Self {
            table_set_id,
            table_id: TableId::next(),
            quiescence,
            chunk_shift: config.chunk_shift,
            chunk_len,
            chunk_mask: chunk_len - 1,
            initial_generation: config.initial_generation,
            release_empty_chunks: config.release_empty_chunks,
            headers: ChunkedArray::new(config.chunk_shift),
            columns_snapshot: AtomicPtr::new(initial_cols),
            state: Mutex::new(TableAllocState {
                chunks: Vec::new(),
                chunk_free: Vec::new(),
                chunk_in_flight: Vec::new(),
                columns: Vec::new(),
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
    pub(crate) fn split_index(&self, index: u32) -> (usize, usize) {
        let idx = index as usize;
        (idx >> self.chunk_shift, idx & (self.chunk_mask as usize))
    }

    /// Register a newly attached column and ensure it has chunks matching all
    /// currently `Present` chunks in this table.
    pub(crate) fn register_column(&self, col: Arc<dyn ColumnChunkOps>) -> Result<(), HostError> {
        let mut st = self.state.lock().unwrap();
        for (chunk_idx, entry) in st.chunks.iter().enumerate() {
            if entry.state == ChunkState::Present {
                col.ensure_chunk(chunk_idx)?;
            }
        }
        st.columns.push(col);
        let new_snap = Box::into_raw(Box::new(ColumnSnapshot(
            st.columns.clone().into_boxed_slice(),
        )));
        let old_snap = self.columns_snapshot.swap(new_snap, Ordering::Release);
        if !old_snap.is_null() {
            // Keep old snapshot pointer alive until `Table::drop` so concurrent
            // lock-free `alloc_draft` readers never see freed memory.
            st.retired_column_snapshots.push(old_snap);
        }
        Ok(())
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

        // Lock-free read of column list: cleanly initialize every registered
        // column for this slot so reuse never exposes stale or base-image bytes.
        let cols_ptr = self.columns_snapshot.load(Ordering::Acquire);
        // SAFETY: `cols_ptr` points to an immutable `ColumnSnapshot` kept alive
        // until `Table::drop`.
        let cols = unsafe { &(*cols_ptr).0 };
        for col in cols.iter() {
            col.init_slot_zero(chunk_idx, slot_in_chunk);
        }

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
        st.restored_live_base += live_count as i64;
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

    // -----------------------------------------------------------------------
    // Internal allocation, magazine refill, limbo draining, chunk release
    // -----------------------------------------------------------------------

    fn pop_free_slot(&self, thread: &RegisteredThread) -> Result<(u32, usize), HostError> {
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

    fn refill_batch(&self, out: &mut Vec<u32>) -> Result<(), HostError> {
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

    fn allocate_new_chunk_locked(&self, st: &mut TableAllocState) -> Result<usize, HostError> {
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
            idx
        };

        let gen_floor = st.chunks[chunk_idx].gen_floor;
        debug_assert!((gen_floor & 1) == 0 && gen_floor < RETIRED_GEN);

        // Allocate backing memory in all registered columns BEFORE publishing
        // header chunk so any resolved handle always sees present column chunks.
        for col in &st.columns {
            col.ensure_chunk(chunk_idx)?;
        }

        // Allocate header chunk via `Host` and explicitly initialize every
        // Header slot to `gen_floor` (never assuming OS returned zeros).
        self.headers.ensure_chunk_with(chunk_idx, |hdr_ptr, _| {
            // SAFETY: `hdr_ptr` points to freshly allocated unshared memory.
            unsafe {
                ptr::write(
                    hdr_ptr,
                    Header {
                        generation: AtomicU32::new(gen_floor),
                    },
                );
            }
        })?;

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
        Ok(chunk_idx)
    }

    fn drain_magazine_limbo(&self, mag_idx: usize, flush_all_free: bool) -> usize {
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

    fn try_detach_empty_chunk_locked(&self, st: &mut TableAllocState, chunk_idx: usize) {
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
            regions,
        });
    }

    fn reap_pending_chunk_releases(&self) {
        let mut st = self.state.lock().unwrap();
        self.reap_pending_chunk_releases_locked(&mut st);
    }

    fn reap_pending_chunk_releases_locked(&self, st: &mut TableAllocState) {
        let safe = self.quiescence.safe_epoch();
        let mut i = 0;
        while i < st.pending_releases.len() {
            if st.pending_releases[i].retire_epoch <= safe {
                let rel = st.pending_releases.swap_remove(i);
                for reg in rel.regions {
                    let _ = host().release_region(reg.id);
                }
                let entry = &mut st.chunks[rel.chunk_idx];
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

    fn abort_draft_slot(&self, mag_idx: usize, index: u32) {
        let mut mag = self.mags[mag_idx].lock().unwrap();
        mag.live_delta -= 1;
        mag.free.push(index);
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
        let st = self.state.get_mut().unwrap();
        for ptr in st.retired_column_snapshots.drain(..) {
            // SAFETY: Each pointer was created via `Box::into_raw` and `Table`
            // is being exclusively dropped.
            unsafe {
                drop(Box::from_raw(ptr));
            }
        }
        let Some(h) = rvisor_kernel_core::try_host() else {
            return;
        };
        for rel in st.pending_releases.drain(..) {
            for reg in rel.regions {
                let _ = h.release_region(reg.id);
            }
        }
    }
}

/// Validated, resolved reference to a live slot within a [`Table<K>`], bound
/// to the lifetime of an [`OnlinePin`].
///
/// Resolving a [`Handle<K>`] once into a `LiveSlot` lets callers access
/// multiple `atomic` or `frozen` columns of the same row with only a single
/// generation check and chunk lookup.
#[derive(Copy, Clone)]
pub struct LiveSlot<'a, K: ObjectKind> {
    pub(crate) table_id: TableId,
    pub(crate) handle: Handle<K>,
    pub(crate) chunk_idx: usize,
    pub(crate) slot_in_chunk: usize,
    _lifetime: PhantomData<&'a ()>,
}

impl<K: ObjectKind> LiveSlot<'_, K> {
    #[inline]
    pub fn handle(&self) -> Handle<K> {
        self.handle
    }

    #[inline]
    pub fn index(&self) -> u32 {
        self.handle.index
    }
}

/// Exclusive handle to a freshly allocated, **unpublished** slot whose header
/// generation is still even.
///
/// Columns (`frozen`, `guarded`, `private`, `atomic`) may be initialized while
/// holding `&mut DraftSlot`. Calling [`Self::publish`] stores the new odd
/// generation with `Ordering::Release` and returns the live [`Handle<K>`].
/// Dropping a `DraftSlot` without calling `publish` returns the slot cleanly.
pub struct DraftSlot<'a, K: ObjectKind> {
    table: &'a Table<K>,
    thread_mag_idx: usize,
    index: u32,
    pub(crate) chunk_idx: usize,
    pub(crate) slot_in_chunk: usize,
    even_gen: u32,
    published: bool,
}

impl<'a, K: ObjectKind> DraftSlot<'a, K> {
    #[inline]
    pub fn table_id(&self) -> TableId {
        self.table.table_id
    }

    /// The row index that will be published.
    #[inline]
    pub fn index(&self) -> u32 {
        self.index
    }

    /// Preview the [`Handle<K>`] that [`Self::publish`] will return (useful for
    /// self-referential structures or pre-recording an owner handle before
    /// publication).
    #[inline]
    pub fn preview_handle(&self) -> Handle<K> {
        Handle::from_raw_parts(self.index, self.even_gen + 1)
    }

    /// Publish this slot by storing its new odd generation with
    /// `Ordering::Release`, making it visible to readers and lock guards.
    pub fn publish(mut self) -> Handle<K> {
        let new_odd = self.even_gen + 1;
        debug_assert!((new_odd & 1) == 1 && new_odd <= MAX_LIVE_GEN);
        let hdr_ptr = self
            .table
            .headers
            .slot_ptr_split(self.chunk_idx, self.slot_in_chunk)
            .expect("draft chunk must be present");
        // SAFETY: Slot is exclusively owned by this `DraftSlot`; Release store
        // publishes all column initializations done before `publish()`.
        unsafe {
            (*hdr_ptr).generation.store(new_odd, Ordering::Release);
        }
        self.published = true;
        Handle::from_raw_parts(self.index, new_odd)
    }
}

impl<K: ObjectKind> Drop for DraftSlot<'_, K> {
    fn drop(&mut self) {
        if !self.published {
            self.table.abort_draft_slot(self.thread_mag_idx, self.index);
        }
    }
}
