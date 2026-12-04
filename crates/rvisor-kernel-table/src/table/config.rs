use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;

use rvisor_kernel_core::{HostError, ObjectKind};

use crate::persist::{ColumnDescriptor, DirtyPageSlice, PersistError};
use crate::quiescence::QuiescenceDomain;
use crate::storage::{ChunkBacking, RegionGuard, StagedChunk, StagedRadix};

use super::core::Table;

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
