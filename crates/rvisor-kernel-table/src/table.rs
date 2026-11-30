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

use crate::column::TableSnapshotCtx;
use crate::handle::Handle;
use crate::persist::{
    BaseChunkPlacement, ChunkFreeState, ColumnDescriptor, ColumnDirtyPages, ColumnKind, ColumnSpec,
    ColumnUpgradePlan, DeltaChunkInput, DeltaChunkMode, DirtyPageSlice, FullChunkInput,
    ParsedDelta, PersistError, SNAPSHOT_PAGE_SIZE, SourceChunkCol, SourceRowView, TableBaseLayout,
    TableDirtySnapshot, TableSchemaDescriptor, TableSchemaUpgrade, TableSnapshotInfo,
    checked_align_up, encode_delta_image, encode_full_image, is_all_zero, parse_base_layout,
    parse_delta, query_region_dirty_pages,
};
use crate::plain::CachePadded;
use crate::quiescence::{OnlinePin, QuiescenceDomain, RegisteredThread};
use crate::storage::{
    ChunkBacking, ChunkedArray, DIRECT_CHUNKS, MAX_CHUNKS, RegionGuard, StagedChunk, StagedRadix,
};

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
/// across chunk allocation, slot zero-initialization on reuse, empty-chunk
/// detachment/release, and Package S2 table persistence.
pub(crate) trait ColumnChunkOps: Send + Sync {
    /// Persistence descriptor for this column.
    fn descriptor(&self) -> &ColumnDescriptor;

    /// Required backing byte length of one chunk (rounded up to host page size).
    fn chunk_byte_len(&self) -> usize;

    /// Allocate chunk `chunk_idx` via [`Host`] and initialize all slots cleanly.
    fn ensure_chunk(&self, chunk_idx: usize) -> Result<(), HostError>;

    /// Attach a page-aligned sub-slice of a shared per-chunk slab to `chunk_idx`
    /// and initialize all slots cleanly.
    fn attach_slab_chunk(
        &self,
        chunk_idx: usize,
        slab: Arc<RegionGuard>,
        byte_offset: usize,
        byte_len: usize,
    ) -> Result<(), HostError>;

    /// `true` if all-zero bytes are already a valid initial value for this
    /// column's slots (crate-certified `Plain`/`AtomicRow` or lock column).
    fn is_zero_fill_init(&self) -> bool;

    /// Detach chunk `chunk_idx` from the column spine and return its
    /// [`ChunkBacking`] for post-quiescence release.
    fn detach_chunk(&self, chunk_idx: usize) -> Option<ChunkBacking>;

    /// Initialize slot `(chunk_idx, slot_in_chunk)` cleanly to zero on slot
    /// allocation/reuse (never exposing stale or base-image bytes; for atomic
    /// columns, uses atomic stores through `&` without forming `&mut`).
    fn init_slot_zero(&self, chunk_idx: usize, slot_in_chunk: usize);

    /// Total bytes currently held from [`Host`] by this column.
    fn allocated_bytes(&self) -> usize;

    /// Serialize an entire present chunk `chunk_idx` into `dst`
    /// (`dst.len() == self.chunk_byte_len()`) with deterministic zero padding.
    /// No-op for non-persisted columns (`LockColumn`).
    fn dump_chunk_bytes(&self, chunk_idx: usize, dst: &mut [u8]) -> Result<(), PersistError>;

    /// Serialize one 4 KiB page `[page_offset..page_offset + dst.len())` of
    /// present chunk `chunk_idx` with deterministic zero padding.
    /// No-op for non-persisted columns (`LockColumn`).
    fn dump_chunk_page_bytes(
        &self,
        chunk_idx: usize,
        page_offset: usize,
        dst: &mut [u8],
    ) -> Result<(), PersistError>;

    /// Query dirty 4 KiB pages for present chunk `chunk_idx` via
    /// `host().dirty_pages(...)`. Always returns empty for `LockColumn`.
    fn dirty_pages_in_chunk(&self, chunk_idx: usize) -> Result<Vec<DirtyPageSlice>, PersistError>;

    /// Privately allocate a fresh zeroed/unlocked chunk `chunk_idx` WITHOUT
    /// publishing it into the column spine.
    fn stage_zero_chunk(&self, chunk_idx: usize) -> Result<StagedChunk, HostError>;

    /// Privately allocate a fresh anonymous chunk `chunk_idx` and populate all
    /// slots from serialized chunk bytes `src` WITHOUT publishing it into the
    /// column spine. For `LockColumn`, stages a fresh unlocked chunk without
    /// reading `src`.
    fn stage_chunk_from_bytes(
        &self,
        chunk_idx: usize,
        src: &[u8],
    ) -> Result<StagedChunk, PersistError>;

    /// Privately map a read-only private (`MAP_PRIVATE`) base mapping for
    /// `chunk_idx` from `(source_id, file_offset)` WITHOUT touching its pages
    /// and WITHOUT publishing it into the column spine. For `LockColumn`,
    /// stages a fresh unlocked anonymous chunk instead of mapping.
    ///
    /// # Safety
    /// Caller guarantees `(source_id, file_offset, chunk_byte_len)` holds valid
    /// serialized chunk bytes matching this column's schema descriptor (or
    /// becomes valid after exclusive overlays on the private `StagedChunk`).
    unsafe fn stage_readonly_private_chunk(
        &self,
        chunk_idx: usize,
        source_id: u64,
        file_offset: u64,
    ) -> Result<StagedChunk, HostError>;

    /// Overlay one dirty 4 KiB page at `page_offset` into a privately staged,
    /// not-yet-published chunk. No-op for `LockColumn`.
    fn overlay_staged_chunk_page_bytes(
        &self,
        staged: &mut StagedChunk,
        page_offset: usize,
        page_bytes: &[u8],
    ) -> Result<(), PersistError>;

    /// Populate one slot `slot_in_chunk` inside a privately staged,
    /// not-yet-published chunk from packed `elem_size` bytes (used during
    /// schema upgrade row transformations).
    fn write_staged_slot_from_plain_bytes(
        &self,
        staged: &mut StagedChunk,
        slot_in_chunk: usize,
        src: &[u8],
    ) -> Result<(), PersistError>;

    /// Privately preallocate overflow radix nodes needed to commit
    /// `chunk_indices` without touching the live column spine.
    fn stage_radix_for_chunks(&self, chunk_indices: &[usize]) -> Result<StagedRadix, HostError>;

    /// Infallibly publish all privately staged chunks and overflow radix nodes
    /// into a freshly empty column spine (zero `Host` calls, zero errors).
    fn commit_staged_chunks(&self, radix: StagedRadix, chunks: Vec<StagedChunk>);

    /// Detach and release all chunks attached to this column (used exclusively
    /// by `register_column_with` before the column is ever published).
    fn clear_all_chunks_for_rollback(&self);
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
    _regions: Vec<ChunkBacking>,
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
    /// Per-chunk flag set to `true` when the chunk was freshly allocated via
    /// `Host::alloc_region` since the last snapshot/restore baseline (so
    /// `dump_dirty_delta` emits `DeltaChunkMode::ReplaceZeroed` and prevents
    /// stale base bytes from ever leaking across chunk release + reuse).
    chunk_allocated_since_baseline: Vec<bool>,
    /// Attached columns synchronized with this table's chunks.
    columns: Vec<Arc<dyn ColumnChunkOps>>,
    /// Next auto-assigned ID for persisted columns (starts at 1; 0 is Header).
    next_persisted_col_id: u32,
    /// Next auto-assigned ID for non-persisted lock columns (independent from
    /// persisted columns so adding/removing locks never alters schema IDs).
    next_lock_col_id: u32,
    /// Digest of the base or last applied snapshot (used as default
    /// `parent_digest` for `dump_dirty_delta`).
    last_snapshot_digest: u64,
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

    /// Create a new [`Table<K>`] scoped to this [`TableSet`] with default
    /// `schema_version = 1`.
    pub fn create_table<K: ObjectKind>(&self, config: TableConfig) -> Table<K> {
        Table::with_set(self.id, Arc::clone(&self.quiescence), config)
    }

    /// Create a new [`Table<K>`] scoped to this [`TableSet`] with an explicit
    /// `schema_version`.
    pub fn create_table_with_schema_version<K: ObjectKind>(
        &self,
        config: TableConfig,
        schema_version: u32,
    ) -> Table<K> {
        Table::with_set_and_schema_version(
            self.id,
            Arc::clone(&self.quiescence),
            config,
            schema_version,
        )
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
    schema_version: u32,
    quiescence: Arc<QuiescenceDomain>,
    chunk_shift: u32,
    chunk_len: u32,
    chunk_mask: u32,
    initial_generation: u32,
    release_empty_chunks: bool,
    headers: Arc<ChunkedArray<Header>>,
    snap_ctx: Arc<TableSnapshotCtx>,
    /// Lock-free snapshot of registered columns for hot-path `alloc_draft`.
    columns_snapshot: AtomicPtr<ColumnSnapshot>,
    /// Bit `i` (`i < DIRECT_CHUNKS`) is set when direct chunk `i` was freshly
    /// allocated from a zero-filled `Host::alloc_region` with `gen_floor == 0`,
    /// allowing `alloc_draft` to skip redundant zero-writes on never-used
    /// (`cur_even == 0`) slots of zero-fill-certified columns.
    fresh_zero_direct: AtomicU32,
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

    fn schema_descriptor_locked(&self, st: &TableAllocState) -> TableSchemaDescriptor {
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

    fn overlay_staged_header_page(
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

    fn snapshot_directory_and_free_state_locked(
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

    fn is_freshly_empty_exclusive(&mut self) -> bool {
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

    fn restore_internal(
        &mut self,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        deltas: &[&[u8]],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<TableSnapshotInfo, PersistError> {
        if !self.is_freshly_empty_exclusive() {
            return Err(PersistError::TargetTableNotEmpty);
        }

        let target_schema = self.schema_descriptor();
        let source_schema = &base_layout.info.schema;

        // 0. Validate `initial_generation` matches the target table.
        if base_layout.info.initial_generation != self.initial_generation {
            return Err(PersistError::InitialGenerationMismatch {
                expected: self.initial_generation,
                found: base_layout.info.initial_generation,
            });
        }

        // 1. Validate schema & construct per-target-column upgrade plans.
        let plans = match upgrade {
            None => {
                target_schema.validate_exact_match(source_schema)?;
                (0..target_schema.columns.len())
                    .map(|i| ColumnUpgradePlan::DirectFromSource { source_col_idx: i })
                    .collect::<Vec<_>>()
            }
            Some(hook) => {
                if source_schema.kind_id != target_schema.kind_id {
                    return Err(PersistError::KindMismatch {
                        expected: target_schema.kind_id,
                        found: source_schema.kind_id,
                    });
                }
                if source_schema.chunk_shift != target_schema.chunk_shift {
                    return Err(PersistError::ChunkShiftMismatch {
                        expected: target_schema.chunk_shift,
                        found: source_schema.chunk_shift,
                    });
                }
                let plans = hook.plan(source_schema, &target_schema)?;
                if plans.len() != target_schema.columns.len() {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source_schema.schema_version,
                        to_version: target_schema.schema_version,
                        reason: format!(
                            "upgrade plan length {} != target column count {}",
                            plans.len(),
                            target_schema.columns.len()
                        ),
                    });
                }
                for (dst_idx, plan) in plans.iter().enumerate() {
                    if let ColumnUpgradePlan::DirectFromSource { source_col_idx } = *plan {
                        let Some(src_col) = source_schema.columns.get(source_col_idx) else {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: source_schema.schema_version,
                                to_version: target_schema.schema_version,
                                reason: format!(
                                    "DirectFromSource index {source_col_idx} out of range"
                                ),
                            });
                        };
                        let dst_col = &target_schema.columns[dst_idx];
                        if src_col.kind != dst_col.kind
                            || src_col.elem_size != dst_col.elem_size
                            || src_col.elem_stride != dst_col.elem_stride
                        {
                            return Err(PersistError::UnsupportedSchemaUpgrade {
                                from_version: source_schema.schema_version,
                                to_version: target_schema.schema_version,
                                reason: format!(
                                    "DirectFromSource column `{}` layout mismatch with source `{}`",
                                    dst_col.name, src_col.name
                                ),
                            });
                        }
                    }
                }
                plans
            }
        };

        // 2. Parse & validate all delta layers and strictly linear parent-digest lineage.
        let mut parsed_deltas: Vec<ParsedDelta<'_>> = Vec::with_capacity(deltas.len());
        let mut prev_digest = base_layout.info.image_digest;
        for delta_bytes in deltas {
            let parsed = parse_delta(delta_bytes)?;
            source_schema.validate_exact_match(&parsed.info.schema)?;
            if parsed.info.initial_generation != self.initial_generation {
                return Err(PersistError::InitialGenerationMismatch {
                    expected: self.initial_generation,
                    found: parsed.info.initial_generation,
                });
            }
            let pd = parsed.info.parent_digest;
            if pd != 0 && pd != prev_digest {
                return Err(PersistError::ParentDigestMismatch {
                    expected: prev_digest,
                    found: pd,
                });
            }
            prev_digest = parsed.info.image_digest;
            parsed_deltas.push(parsed);
        }

        self.fresh_zero_direct.store(0, Ordering::Release);
        let final_info = parsed_deltas
            .last()
            .map(|d| &d.info)
            .unwrap_or(&base_layout.info);
        let final_dir = &final_info.chunk_directory;

        // 3. Pre-validate per-chunk lineage (Present chunk must either descend
        //    unbroken from base or have a ReplaceZeroed delta record).
        let mut chunk_last_replace: Vec<Option<usize>> = vec![None; final_dir.len()];
        for (chunk_idx, final_entry) in final_dir.iter().enumerate() {
            if final_entry.state != ChunkState::Present {
                continue;
            }
            let mut last_replace = None;
            for (d_idx, delta) in parsed_deltas.iter().enumerate() {
                if let Some(cd) = delta.chunk_delta(chunk_idx)
                    && cd.mode == DeltaChunkMode::ReplaceZeroed
                {
                    last_replace = Some(d_idx);
                }
            }
            if let Some(k_last) = last_replace {
                // Ensure chunk was not marked non-Present AFTER `k_last`.
                for delta in &parsed_deltas[k_last + 1..] {
                    if delta
                        .info
                        .chunk_directory
                        .get(chunk_idx)
                        .is_none_or(|e| e.state != ChunkState::Present)
                    {
                        return Err(PersistError::CorruptImage(
                            "Present chunk was Absent in an intermediate delta without subsequent ReplaceZeroed",
                        ));
                    }
                }
                chunk_last_replace[chunk_idx] = Some(k_last);
            } else {
                if base_layout.placement(chunk_idx).is_none() {
                    return Err(PersistError::CorruptImage(
                        "Present chunk has neither base placement nor ReplaceZeroed delta",
                    ));
                }
                for delta in &parsed_deltas {
                    if delta
                        .info
                        .chunk_directory
                        .get(chunk_idx)
                        .is_none_or(|e| e.state != ChunkState::Present)
                    {
                        return Err(PersistError::CorruptImage(
                            "Present chunk was released in an intermediate delta without subsequent ReplaceZeroed",
                        ));
                    }
                }
            }
        }

        // 4. Stage, overlay, transform, and validate EVERY chunk into private,
        //    unshared `StagedChunk` + `StagedRadix` regions BEFORE publishing a
        //    single pointer into any `ChunkedArray` spine or mutating `self`.
        //    On any error or panic (e.g. inside `transform_row` or `read_plain`),
        //    dropping the private `RegionGuard`s releases every staged region
        //    with zero quiescence hazards and zero visibility to concurrent
        //    column readers. Only after every chunk & radix node succeeds does
        //    the infallible commit phase publish lock columns, persisted
        //    columns, and finally `Header` chunks last.
        self.apply_restore_exclusive(
            source,
            base_layout,
            &parsed_deltas,
            &plans,
            &chunk_last_replace,
            upgrade,
        )?;

        Ok(final_info.clone())
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_restore_exclusive(
        &mut self,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        parsed_deltas: &[ParsedDelta<'_>],
        plans: &[ColumnUpgradePlan],
        chunk_last_replace: &[Option<usize>],
        upgrade: Option<&dyn TableSchemaUpgrade>,
    ) -> Result<(), PersistError> {
        self.fresh_zero_direct.store(0, Ordering::Release);
        let final_info = parsed_deltas
            .last()
            .map(|d| &d.info)
            .unwrap_or(&base_layout.info);
        let final_dir = &final_info.chunk_directory;
        let source_schema = &base_layout.info.schema;
        let host_ps = host().page_size().max(SNAPSHOT_PAGE_SIZE);
        let needs_transform = plans
            .iter()
            .any(|p| matches!(p, ColumnUpgradePlan::TransformRow));

        let (persisted_cols, lock_cols) = {
            let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            let persisted: Vec<Arc<dyn ColumnChunkOps>> = st
                .columns
                .iter()
                .filter(|c| c.descriptor().persisted)
                .cloned()
                .collect();
            let locks: Vec<Arc<dyn ColumnChunkOps>> = st
                .columns
                .iter()
                .filter(|c| !c.descriptor().persisted)
                .cloned()
                .collect();
            (persisted, locks)
        };

        // Private, unshared staged backing regions per column & for `Header`.
        // Dropping these on any error or unwind cleanly releases all staged
        // `HostRegion`s without ever having published a single pointer.
        let mut staged_lock_chunks: Vec<Vec<StagedChunk>> =
            (0..lock_cols.len()).map(|_| Vec::new()).collect();
        let mut staged_col_chunks: Vec<Vec<StagedChunk>> =
            (0..persisted_cols.len()).map(|_| Vec::new()).collect();
        let mut staged_hdr_chunks: Vec<StagedChunk> = Vec::new();
        let mut present_chunk_indices: Vec<usize> = Vec::new();

        let mut new_chunks: Vec<ChunkDirEntry> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_free: Vec<Vec<u32>> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_in_flight: Vec<u32> = Vec::with_capacity(final_dir.len());
        let mut new_chunk_allocated_since_baseline: Vec<bool> = Vec::with_capacity(final_dir.len());

        let mut total_live: i64 = 0;
        let mut total_retired: usize = 0;

        for (chunk_idx, final_entry) in final_dir.iter().enumerate() {
            if (final_entry.gen_floor & 1) != 0 || final_entry.gen_floor > RETIRED_GEN {
                return Err(PersistError::CorruptImage(
                    "invalid gen_floor in final chunk directory",
                ));
            }
            match final_entry.state {
                ChunkState::Absent => {
                    if final_entry.live_count != 0 || final_entry.retired_count != 0 {
                        return Err(PersistError::CorruptImage(
                            "Absent chunk has non-zero live or retired counts",
                        ));
                    }
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Absent,
                        gen_floor: final_entry.gen_floor,
                        live_count: 0,
                        retired_count: 0,
                        dirty: false,
                    });
                    new_chunk_free.push(Vec::new());
                    new_chunk_in_flight.push(0);
                    new_chunk_allocated_since_baseline.push(false);
                }
                ChunkState::Retired => {
                    if final_entry.live_count != 0 || final_entry.retired_count > self.chunk_len {
                        return Err(PersistError::CorruptImage(
                            "Retired chunk has invalid live or retired counts",
                        ));
                    }
                    total_retired = total_retired
                        .checked_add(final_entry.retired_count as usize)
                        .ok_or(PersistError::CorruptImage("retired_total overflow"))?;
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Retired,
                        gen_floor: final_entry.gen_floor,
                        live_count: 0,
                        retired_count: final_entry.retired_count,
                        dirty: false,
                    });
                    new_chunk_free.push(Vec::new());
                    new_chunk_in_flight.push(0);
                    new_chunk_allocated_since_baseline.push(false);
                }
                ChunkState::Releasing => {
                    return Err(PersistError::CorruptImage(
                        "Releasing chunk state cannot appear in snapshot",
                    ));
                }
                ChunkState::Present => {
                    let base_row_u64 = (chunk_idx as u64)
                        .checked_shl(self.chunk_shift)
                        .ok_or(PersistError::CorruptImage("chunk_idx row index overflow"))?;
                    let max_row_u64 = base_row_u64
                        .checked_add((self.chunk_len - 1) as u64)
                        .ok_or(PersistError::CorruptImage("chunk_idx row index overflow"))?;
                    let base_row = u32::try_from(base_row_u64).map_err(|_| {
                        PersistError::CorruptImage("chunk_idx exceeds u32 row space")
                    })?;
                    if u32::try_from(max_row_u64).is_err() {
                        return Err(PersistError::CorruptImage(
                            "chunk_idx exceeds u32 row space",
                        ));
                    }

                    // 1. Stage freshly unlocked lock columns privately (never persisted!).
                    for (lc_idx, lc) in lock_cols.iter().enumerate() {
                        staged_lock_chunks[lc_idx].push(lc.stage_zero_chunk(chunk_idx)?);
                    }

                    let last_replace = chunk_last_replace[chunk_idx];
                    let placement = if last_replace.is_none() {
                        Some(
                            base_layout
                                .placement(chunk_idx)
                                .expect("validated base placement"),
                        )
                    } else {
                        None
                    };

                    let mut chunk_dirty_hint = last_replace.is_some();

                    // 2. If any target column uses `TransformRow`, materialize
                    //    effective source Header bytes & source column buffers
                    //    and validate every header word (`g != u32::MAX`,
                    //    `g >= gen_floor`, and parity counts) BEFORE invoking
                    //    `hook.transform_row`.
                    let (source_hdr_gens, source_col_bufs) = if needs_transform {
                        let hdr_buf = self.materialize_source_header_for_chunk(
                            chunk_idx,
                            source,
                            base_layout,
                            placement,
                            parsed_deltas,
                            last_replace,
                            host_ps,
                        )?;
                        let mut gens = Vec::with_capacity(self.chunk_len as usize);
                        let mut src_live = 0u32;
                        let mut src_retired = 0u32;
                        for slot in 0..self.chunk_len as usize {
                            let off = slot * 4;
                            let g = u32::from_le_bytes([
                                hdr_buf[off],
                                hdr_buf[off + 1],
                                hdr_buf[off + 2],
                                hdr_buf[off + 3],
                            ]);
                            if g == u32::MAX {
                                return Err(PersistError::CorruptImage(
                                    "source Header contains forbidden generation u32::MAX",
                                ));
                            }
                            if g < final_entry.gen_floor {
                                return Err(PersistError::CorruptImage(
                                    "source Header generation below chunk gen_floor",
                                ));
                            }
                            if (g & 1) == 1 {
                                src_live += 1;
                            } else if g >= RETIRED_GEN {
                                src_retired += 1;
                            }
                            gens.push(g);
                        }
                        if src_live != final_entry.live_count
                            || src_retired != final_entry.retired_count
                        {
                            return Err(PersistError::CorruptImage(
                                "source Header parity counts do not match ChunkDirectory metadata",
                            ));
                        }
                        let bufs = self.materialize_source_columns_for_chunk(
                            chunk_idx,
                            source,
                            base_layout,
                            placement,
                            parsed_deltas,
                            last_replace,
                            host_ps,
                        )?;
                        (Some(gens), Some(bufs))
                    } else {
                        (None, None)
                    };

                    // 3. Stage EVERY persisted target column privately (apply
                    //    all overlays and `transform_row` BEFORE publication!).
                    for (dst_idx, dst_col) in persisted_cols.iter().enumerate() {
                        match plans[dst_idx] {
                            ColumnUpgradePlan::ZeroDefault => {
                                let staged = dst_col.stage_zero_chunk(chunk_idx)?;
                                staged_col_chunks[dst_idx].push(staged);
                                chunk_dirty_hint = true;
                            }
                            ColumnUpgradePlan::DirectFromSource { source_col_idx } => {
                                let (staged, col_touched) = self.stage_direct_column_chunk(
                                    chunk_idx,
                                    dst_col.as_ref(),
                                    source_col_idx,
                                    source,
                                    placement,
                                    parsed_deltas,
                                    last_replace,
                                    host_ps,
                                )?;
                                staged_col_chunks[dst_idx].push(staged);
                                if col_touched {
                                    chunk_dirty_hint = true;
                                }
                            }
                            ColumnUpgradePlan::TransformRow => {
                                let hook =
                                    upgrade.expect("TransformRow requires TableSchemaUpgrade hook");
                                let bufs = source_col_bufs
                                    .as_ref()
                                    .expect("source buffers materialized for TransformRow");
                                let hdr_gens = source_hdr_gens.as_ref().expect(
                                    "source header generations materialized for TransformRow",
                                );
                                let mut staged = dst_col.stage_zero_chunk(chunk_idx)?;
                                chunk_dirty_hint = true;

                                let mut src_cols_view =
                                    Vec::with_capacity(source_schema.columns.len());
                                for (i, desc) in source_schema.columns.iter().enumerate() {
                                    let bytes = bufs.get(i).ok_or(PersistError::CorruptImage(
                                        "missing materialized source column buffer",
                                    ))?;
                                    src_cols_view.push(SourceChunkCol {
                                        elem_size: desc.elem_size as usize,
                                        elem_stride: desc.elem_stride as usize,
                                        bytes: bytes.as_slice(),
                                    });
                                }

                                let dst_desc = dst_col.descriptor();
                                let mut row_dst = vec![0u8; dst_desc.elem_size as usize];

                                for (slot, &g) in hdr_gens.iter().enumerate() {
                                    if (g & 1) == 1 {
                                        row_dst.fill(0);
                                        let row_view = SourceRowView::new(
                                            source_schema,
                                            base_row + slot as u32,
                                            g,
                                            &src_cols_view,
                                            slot,
                                        );
                                        hook.transform_row(
                                            dst_idx,
                                            dst_desc,
                                            &row_view,
                                            &mut row_dst,
                                        )?;
                                        dst_col.write_staged_slot_from_plain_bytes(
                                            &mut staged,
                                            slot,
                                            &row_dst,
                                        )?;
                                    }
                                }
                                staged_col_chunks[dst_idx].push(staged);
                            }
                        }
                    }

                    // 4. Stage the `Header` chunk privately (still NOT published!).
                    let (staged_hdr, hdr_touched) = self.stage_header_chunk(
                        chunk_idx,
                        source,
                        placement,
                        parsed_deltas,
                        last_replace,
                        host_ps,
                    )?;
                    if hdr_touched {
                        chunk_dirty_hint = true;
                    }

                    // 5. Defense-in-depth validation of `chunk_free_state` and
                    //    per-chunk free list reconstruction:
                    //    - For clean `MappedBase` chunks (no ReplaceZeroed, no
                    //      delta header overlays, no TransformRow), verify that
                    //      `final_info`'s `chunk_free_state` and `gen_floor`
                    //      match `base_layout.info` (rejecting deltas that spoof
                    //      `chunk_free_state` without touching Header pages!),
                    //      and reconstruct `free_list` strictly from the
                    //      validated bitmap WITHOUT touching any `Header` page
                    //      (keeping `Header` pages genuinely unfaulted for lazy
                    //      pager restore!).
                    //    - Otherwise, scan and validate every `Header` word on
                    //      the private `staged_hdr` (`g != u32::MAX`,
                    //      `g >= gen_floor`, parity counts, and exact bitmap
                    //      agreement with `chunk_free_state`).
                    let free_state = final_info
                        .chunk_free_state
                        .binary_search_by_key(&chunk_idx, |fs| fs.chunk_idx)
                        .ok()
                        .map(|pos| &final_info.chunk_free_state[pos])
                        .ok_or(PersistError::CorruptImage(
                            "missing chunk_free_state entry for Present chunk",
                        ))?;
                    validate_chunk_free_state(free_state, final_entry, self.chunk_len as usize)?;

                    let (live_count, retired_count, free_list) = if matches!(
                        source,
                        RestoreSource::MappedBase { .. }
                    ) && last_replace.is_none()
                        && !hdr_touched
                        && !needs_transform
                    {
                        let base_entry = base_layout.info.chunk_directory.get(chunk_idx).ok_or(
                            PersistError::CorruptImage(
                                "missing base chunk directory entry for untouched MappedBase chunk",
                            ),
                        )?;
                        if base_entry.state != ChunkState::Present {
                            return Err(PersistError::CorruptImage(
                                "untouched MappedBase chunk is not Present in base layout",
                            ));
                        }
                        let base_free_state = base_layout
                            .info
                            .chunk_free_state
                            .binary_search_by_key(&chunk_idx, |fs| fs.chunk_idx)
                            .ok()
                            .map(|pos| &base_layout.info.chunk_free_state[pos])
                            .ok_or(PersistError::CorruptImage(
                                "missing base chunk_free_state for untouched MappedBase chunk",
                            ))?;
                        if final_entry.gen_floor != base_entry.gen_floor
                            || final_entry.live_count != base_entry.live_count
                            || final_entry.retired_count != base_entry.retired_count
                            || free_state != base_free_state
                        {
                            return Err(PersistError::CorruptImage(
                                "untouched MappedBase chunk free_state or gen_floor differs from base",
                            ));
                        }

                        let mut fl = Vec::with_capacity(free_state.free_count as usize);
                        for word_idx in (0..free_state.free_bitmap.len()).rev() {
                            let mut w = free_state.free_bitmap[word_idx];
                            while w != 0 {
                                let bit = 63 - w.leading_zeros() as usize;
                                let offset = word_idx * 64 + bit;
                                debug_assert!(offset < self.chunk_len as usize);
                                fl.push(base_row + offset as u32);
                                w &= !(1u64 << bit);
                            }
                        }
                        (free_state.live_count, free_state.retired_count, fl)
                    } else {
                        let hdr_base = staged_hdr.region().base as *const Header;
                        debug_assert!(!hdr_base.is_null());
                        let mut live_count = 0u32;
                        let mut retired_count = 0u32;
                        let mut fl = Vec::new();
                        for offset in (0..self.chunk_len).rev() {
                            // SAFETY: `staged_hdr` is privately owned and holds
                            // `chunk_len` initialized `Header`s.
                            let g = unsafe {
                                (*hdr_base.add(offset as usize))
                                    .generation
                                    .load(Ordering::Acquire)
                            };
                            if g == u32::MAX {
                                return Err(PersistError::CorruptImage(
                                    "restored Header contains forbidden generation u32::MAX",
                                ));
                            }
                            if g < final_entry.gen_floor {
                                return Err(PersistError::CorruptImage(
                                    "restored Header generation below chunk gen_floor",
                                ));
                            }
                            if (g & 1) == 1 {
                                live_count += 1;
                            } else if g >= RETIRED_GEN {
                                retired_count += 1;
                            } else {
                                if !free_state.is_free(offset as usize) {
                                    return Err(PersistError::CorruptImage(
                                        "restored Header free slot missing from chunk_free_state bitmap",
                                    ));
                                }
                                fl.push(base_row + offset);
                            }
                        }

                        if live_count != final_entry.live_count
                            || retired_count != final_entry.retired_count
                            || fl.len() != free_state.free_count as usize
                        {
                            return Err(PersistError::CorruptImage(
                                "restored Header parity counts do not match ChunkDirectory/free metadata",
                            ));
                        }
                        (live_count, retired_count, fl)
                    };

                    total_live += live_count as i64;
                    total_retired = total_retired
                        .checked_add(retired_count as usize)
                        .ok_or(PersistError::CorruptImage("retired_total overflow"))?;
                    staged_hdr_chunks.push(staged_hdr);
                    present_chunk_indices.push(chunk_idx);
                    new_chunks.push(ChunkDirEntry {
                        state: ChunkState::Present,
                        gen_floor: final_entry.gen_floor,
                        live_count,
                        retired_count,
                        dirty: chunk_dirty_hint,
                    });
                    new_chunk_free.push(free_list);
                    new_chunk_in_flight.push(live_count);
                    new_chunk_allocated_since_baseline.push(false);
                }
            }
        }

        // 6. Stage ALL overflow radix index nodes privately BEFORE entering the
        //    infallible commit phase so even OOM during radix allocation drops
        //    every staged chunk/radix node cleanly with zero published pointers.
        let mut staged_lock_radix = Vec::with_capacity(lock_cols.len());
        for lc in &lock_cols {
            staged_lock_radix.push(lc.stage_radix_for_chunks(&present_chunk_indices)?);
        }
        let mut staged_col_radix = Vec::with_capacity(persisted_cols.len());
        for col in &persisted_cols {
            staged_col_radix.push(col.stage_radix_for_chunks(&present_chunk_indices)?);
        }
        let staged_hdr_radix = self
            .headers
            .stage_radix_for_chunks(&present_chunk_indices)?;

        // 7. INFALLIBLE COMMIT PHASE (zero `Host` calls, zero fallible steps!):
        //    Publish lock columns first, then persisted data columns, and
        //    publish ALL `Header` chunks LAST so any resolved handle always
        //    observes fully restored, overlaid, and validated column chunks.
        for ((lc, radix), chunks) in lock_cols
            .iter()
            .zip(staged_lock_radix)
            .zip(staged_lock_chunks)
        {
            lc.commit_staged_chunks(radix, chunks);
        }
        for ((col, radix), chunks) in persisted_cols
            .iter()
            .zip(staged_col_radix)
            .zip(staged_col_chunks)
        {
            col.commit_staged_chunks(radix, chunks);
        }
        self.headers
            .commit_staged_chunks(staged_hdr_radix, staged_hdr_chunks);

        {
            let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            st.chunks = new_chunks;
            st.chunk_free = new_chunk_free;
            st.chunk_in_flight = new_chunk_in_flight;
            st.chunk_allocated_since_baseline = new_chunk_allocated_since_baseline;
            st.restored_live_base = total_live;
            st.retired_total = total_retired;
            st.last_snapshot_digest = final_info.image_digest;
        }
        for mag_cell in &mut self.mags {
            let mag = mag_cell.get_mut().unwrap_or_else(|e| e.into_inner());
            mag.free.clear();
            mag.limbo.clear();
            mag.frees_since_drain = 0;
            mag.live_delta = 0;
        }
        Ok(())
    }

    fn stage_header_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<(StagedChunk, bool), PersistError> {
        let mut touched = false;
        let min_hdr_bytes = (self.chunk_len as usize)
            .checked_mul(4)
            .ok_or(PersistError::CorruptImage("header chunk byte overflow"))?;
        let (mut staged, delta_start) =
            match last_replace {
                Some(k_last) => {
                    let staged = self.headers.stage_chunk_with(chunk_idx, |hdr_ptr, _| {
                        // SAFETY: Freshly allocated private unshared staged region slot.
                        unsafe {
                            ptr::write(
                                hdr_ptr,
                                Header {
                                    generation: AtomicU32::new(0),
                                },
                            );
                        }
                    })?;
                    touched = true;
                    (staged, k_last)
                }
                None => {
                    let p = placement.expect("base placement required when last_replace is None");
                    let staged =
                        match source {
                            RestoreSource::FullBytes(full_bytes) => {
                                let start = usize::try_from(p.header_offset).map_err(|_| {
                                    PersistError::CorruptImage("header offset exceeds usize")
                                })?;
                                let end = start.checked_add(p.header_len as usize).ok_or(
                                    PersistError::CorruptImage("header chunk byte range overflow"),
                                )?;
                                let hdr_slice = full_bytes.get(start..end).ok_or(
                                    PersistError::CorruptImage("header chunk bytes out of bounds"),
                                )?;
                                if hdr_slice.len() < min_hdr_bytes {
                                    return Err(PersistError::CorruptImage(
                                        "header chunk bytes shorter than chunk_len * 4",
                                    ));
                                }
                                self.headers.stage_chunk_with(chunk_idx, |hdr_ptr, slot| {
                                    let off = slot * 4;
                                    let val = u32::from_le_bytes([
                                        hdr_slice[off],
                                        hdr_slice[off + 1],
                                        hdr_slice[off + 2],
                                        hdr_slice[off + 3],
                                    ]);
                                    // SAFETY: Freshly allocated private unshared staged region slot.
                                    unsafe {
                                        ptr::write(
                                            hdr_ptr,
                                            Header {
                                                generation: AtomicU32::new(val),
                                            },
                                        );
                                    }
                                })?
                            }
                            RestoreSource::MappedBase { source_id } => {
                                let expected_len = self.headers.chunk_byte_len();
                                if !p.header_offset.is_multiple_of(host_ps as u64)
                                    || (p.header_len as usize) != expected_len
                                {
                                    return Err(PersistError::IncompatibleBaseAlignment {
                                        host_page_size: host_ps,
                                        offset: p.header_offset,
                                        stored_len: p.header_len,
                                        expected_len,
                                    });
                                }
                                // SAFETY: Validated base image alignment, schema, and
                                // placement for `Header` generation words.
                                unsafe {
                                    self.headers.stage_readonly_private_chunk(
                                        chunk_idx,
                                        source_id,
                                        p.header_offset,
                                    )?
                                }
                            }
                        };
                    (staged, 0)
                }
            };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for page in &cd.header_pages {
                    self.overlay_staged_header_page(&mut staged, page.page_offset, page.bytes)?;
                    touched = true;
                }
            }
        }
        Ok((staged, touched))
    }

    #[allow(clippy::too_many_arguments)]
    fn stage_direct_column_chunk(
        &self,
        chunk_idx: usize,
        dst_col: &dyn ColumnChunkOps,
        source_col_idx: usize,
        source: RestoreSource<'_>,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<(StagedChunk, bool), PersistError> {
        let mut touched = false;
        let (mut staged, delta_start) = match last_replace {
            Some(k_last) => {
                let staged = dst_col.stage_zero_chunk(chunk_idx)?;
                touched = true;
                (staged, k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                let &(src_off, src_len) =
                    p.column_offsets
                        .get(source_col_idx)
                        .ok_or(PersistError::CorruptImage(
                            "source_col_idx out of bounds in base placement",
                        ))?;
                let staged = match source {
                    RestoreSource::FullBytes(full_bytes) => {
                        let start = usize::try_from(src_off).map_err(|_| {
                            PersistError::CorruptImage("column offset exceeds usize")
                        })?;
                        let end = start.checked_add(src_len as usize).ok_or(
                            PersistError::CorruptImage("column chunk byte range overflow"),
                        )?;
                        let col_slice =
                            full_bytes
                                .get(start..end)
                                .ok_or(PersistError::CorruptImage(
                                    "column chunk bytes out of bounds",
                                ))?;
                        dst_col.stage_chunk_from_bytes(chunk_idx, col_slice)?
                    }
                    RestoreSource::MappedBase { source_id } => {
                        if !dst_col.descriptor().direct_map_compatible {
                            return Err(PersistError::ColumnNotDirectMappable {
                                column_name: dst_col.descriptor().name.clone(),
                            });
                        }
                        let expected_len = dst_col.chunk_byte_len();
                        if !src_off.is_multiple_of(host_ps as u64)
                            || (src_len as usize) != expected_len
                        {
                            return Err(PersistError::IncompatibleBaseAlignment {
                                host_page_size: host_ps,
                                offset: src_off,
                                stored_len: src_len,
                                expected_len,
                            });
                        }
                        // SAFETY: Validated schema, `direct_map_compatible`,
                        // alignment, and byte length against base layout.
                        unsafe {
                            dst_col.stage_readonly_private_chunk(chunk_idx, source_id, src_off)?
                        }
                    }
                };
                (staged, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for col_d in &cd.col_deltas {
                    if col_d.col_idx == source_col_idx {
                        for page in &col_d.pages {
                            dst_col.overlay_staged_chunk_page_bytes(
                                &mut staged,
                                page.page_offset,
                                page.bytes,
                            )?;
                            touched = true;
                        }
                    }
                }
            }
        }
        Ok((staged, touched))
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_source_header_for_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<Vec<u8>, PersistError> {
        let base_ps = base_layout.info.page_size as usize;
        let min_hdr_bytes = (self.chunk_len as usize)
            .checked_mul(4)
            .ok_or(PersistError::CorruptImage("source header size overflow"))?;

        let (mut hdr_buf, delta_start) = match last_replace {
            Some(k_last) => {
                let len = checked_align_up(min_hdr_bytes.max(base_ps), base_ps).ok_or(
                    PersistError::CorruptImage("source header alignment overflow"),
                )?;
                (vec![0u8; len], k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                let hdr_len = p.header_len as usize;
                if hdr_len < min_hdr_bytes {
                    return Err(PersistError::CorruptImage(
                        "source header chunk shorter than chunk_len * 4",
                    ));
                }
                let buf = match source {
                    RestoreSource::FullBytes(full_bytes) => {
                        let start = usize::try_from(p.header_offset).map_err(|_| {
                            PersistError::CorruptImage("source header offset exceeds usize")
                        })?;
                        let end = start
                            .checked_add(hdr_len)
                            .ok_or(PersistError::CorruptImage(
                                "source header byte range overflow",
                            ))?;
                        let slice =
                            full_bytes
                                .get(start..end)
                                .ok_or(PersistError::CorruptImage(
                                    "source header bytes out of bounds",
                                ))?;
                        slice.to_vec()
                    }
                    RestoreSource::MappedBase { source_id } => {
                        let aligned_len = checked_align_up(hdr_len, host_ps).ok_or(
                            PersistError::CorruptImage("source header length alignment overflow"),
                        )?;
                        if !p.header_offset.is_multiple_of(host_ps as u64)
                            || !hdr_len.is_multiple_of(host_ps)
                        {
                            return Err(PersistError::IncompatibleBaseAlignment {
                                host_page_size: host_ps,
                                offset: p.header_offset,
                                stored_len: p.header_len,
                                expected_len: aligned_len,
                            });
                        }
                        let tmp =
                            host().map_readonly_private(source_id, p.header_offset, hdr_len)?;
                        let tmp_guard = RegionGuard::new(tmp);
                        let reg = tmp_guard.region();
                        if reg.base == 0 || reg.len < hdr_len {
                            return Err(PersistError::Host(HostError::InvalidArgument));
                        }
                        // SAFETY: `reg.base` is non-null and `reg.len >= hdr_len`
                        // bytes from `Host::map_readonly_private`; `tmp_guard`
                        // guarantees `release_region` even on panic.
                        unsafe {
                            core::slice::from_raw_parts(reg.base as *const u8, hdr_len).to_vec()
                        }
                    }
                };
                (buf, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for page in &cd.header_pages {
                    let end = page.page_offset.checked_add(page.bytes.len()).ok_or(
                        PersistError::CorruptImage("source header delta overlay offset overflow"),
                    )?;
                    if end > hdr_buf.len() {
                        return Err(PersistError::CorruptImage(
                            "source header delta overlay exceeds header chunk length",
                        ));
                    }
                    hdr_buf[page.page_offset..end].copy_from_slice(page.bytes);
                }
            }
        }
        Ok(hdr_buf)
    }

    #[allow(clippy::too_many_arguments)]
    fn materialize_source_columns_for_chunk(
        &self,
        chunk_idx: usize,
        source: RestoreSource<'_>,
        base_layout: &TableBaseLayout,
        placement: Option<&BaseChunkPlacement>,
        parsed_deltas: &[ParsedDelta<'_>],
        last_replace: Option<usize>,
        host_ps: usize,
    ) -> Result<Vec<Vec<u8>>, PersistError> {
        let source_schema = &base_layout.info.schema;
        let base_ps = base_layout.info.page_size as usize;
        let chunk_len = self.chunk_len as usize;

        let (mut bufs, delta_start) = match last_replace {
            Some(k_last) => {
                let mut v = Vec::with_capacity(source_schema.columns.len());
                for desc in &source_schema.columns {
                    let raw = chunk_len.checked_mul(desc.elem_stride as usize).ok_or(
                        PersistError::CorruptImage("source column byte size overflow"),
                    )?;
                    let len = checked_align_up(raw.max(base_ps), base_ps).ok_or(
                        PersistError::CorruptImage("source column alignment overflow"),
                    )?;
                    v.push(vec![0u8; len]);
                }
                (v, k_last)
            }
            None => {
                let p = placement.expect("base placement required when last_replace is None");
                if p.column_offsets.len() != source_schema.columns.len() {
                    return Err(PersistError::CorruptImage(
                        "base chunk placement column count does not match source schema",
                    ));
                }
                let mut v = Vec::with_capacity(source_schema.columns.len());
                for &(src_off, src_len) in &p.column_offsets {
                    let src_len_usize = src_len as usize;
                    match source {
                        RestoreSource::FullBytes(full_bytes) => {
                            let start = usize::try_from(src_off).map_err(|_| {
                                PersistError::CorruptImage("source column offset exceeds usize")
                            })?;
                            let end = start.checked_add(src_len_usize).ok_or(
                                PersistError::CorruptImage("source column byte range overflow"),
                            )?;
                            let slice =
                                full_bytes
                                    .get(start..end)
                                    .ok_or(PersistError::CorruptImage(
                                        "source column bytes out of bounds",
                                    ))?;
                            v.push(slice.to_vec());
                        }
                        RestoreSource::MappedBase { source_id } => {
                            let expected_len = checked_align_up(src_len_usize, host_ps).ok_or(
                                PersistError::CorruptImage("source column alignment overflow"),
                            )?;
                            if !src_off.is_multiple_of(host_ps as u64)
                                || !src_len_usize.is_multiple_of(host_ps)
                            {
                                return Err(PersistError::IncompatibleBaseAlignment {
                                    host_page_size: host_ps,
                                    offset: src_off,
                                    stored_len: src_len,
                                    expected_len,
                                });
                            }
                            let tmp =
                                host().map_readonly_private(source_id, src_off, src_len_usize)?;
                            let tmp_guard = RegionGuard::new(tmp);
                            let reg = tmp_guard.region();
                            if reg.base == 0 || reg.len < src_len_usize {
                                return Err(PersistError::Host(HostError::InvalidArgument));
                            }
                            // SAFETY: `reg.base` is non-null and `reg.len >= src_len_usize`
                            // readable bytes from `Host::map_readonly_private`;
                            // `tmp_guard` guarantees `release_region` even on panic.
                            let copy = unsafe {
                                core::slice::from_raw_parts(reg.base as *const u8, src_len_usize)
                                    .to_vec()
                            };
                            drop(tmp_guard);
                            v.push(copy);
                        }
                    }
                }
                (v, 0)
            }
        };

        for delta in &parsed_deltas[delta_start..] {
            if let Some(cd) = delta.chunk_delta(chunk_idx) {
                for col_d in &cd.col_deltas {
                    let buf = bufs
                        .get_mut(col_d.col_idx)
                        .ok_or(PersistError::CorruptImage(
                            "source delta col_idx out of bounds",
                        ))?;
                    for page in &col_d.pages {
                        let end = page.page_offset.checked_add(page.bytes.len()).ok_or(
                            PersistError::CorruptImage("source delta overlay offset overflow"),
                        )?;
                        if end > buf.len() {
                            return Err(PersistError::CorruptImage(
                                "source delta overlay exceeds column chunk length",
                            ));
                        }
                        buf[page.page_offset..end].copy_from_slice(page.bytes);
                    }
                }
            }
        }
        Ok(bufs)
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

    fn abort_draft_slot(&self, mag_idx: usize, index: u32) {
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

/// Defense-in-depth validation of `ChunkFreeState` invariants right inside
/// `apply_restore_exclusive` (guards against callers mutating public fields on
/// `TableBaseLayout` / `TableSnapshotInfo` after parsing).
fn validate_chunk_free_state(
    free_state: &ChunkFreeState,
    dir_entry: &ChunkDirEntry,
    chunk_len: usize,
) -> Result<(), PersistError> {
    if free_state.live_count != dir_entry.live_count
        || free_state.retired_count != dir_entry.retired_count
    {
        return Err(PersistError::CorruptImage(
            "chunk_free_state counts do not match ChunkDirectory",
        ));
    }
    let total = (free_state.live_count as u64)
        + (free_state.retired_count as u64)
        + (free_state.free_count as u64);
    if total != chunk_len as u64 {
        return Err(PersistError::CorruptImage(
            "chunk_free_state live + retired + free != chunk_len",
        ));
    }
    let expected_words = chunk_len.div_ceil(64);
    if free_state.free_bitmap.len() != expected_words {
        return Err(PersistError::CorruptImage(
            "chunk_free_state bitmap word count mismatch",
        ));
    }
    let tail_bits = chunk_len % 64;
    let last_word_mask = if tail_bits == 0 {
        u64::MAX
    } else {
        (1u64 << tail_bits) - 1
    };
    let mut popcount = 0u64;
    for (w_idx, &word) in free_state.free_bitmap.iter().enumerate() {
        if w_idx + 1 == expected_words && (word & !last_word_mask) != 0 {
            return Err(PersistError::CorruptImage(
                "chunk_free_state bitmap has out-of-range bits set",
            ));
        }
        popcount += word.count_ones() as u64;
    }
    if popcount != free_state.free_count as u64 {
        return Err(PersistError::CorruptImage(
            "chunk_free_state bitmap popcount does not match free_count",
        ));
    }
    Ok(())
}

#[derive(Copy, Clone)]
enum RestoreSource<'a> {
    FullBytes(&'a [u8]),
    MappedBase { source_id: u64 },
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
