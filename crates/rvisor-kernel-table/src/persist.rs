//! Table persistence, schema descriptors, dirty-page queries, binary snapshot
//! encoding/decoding (full + incremental delta), and schema upgrade hooks
//! (`rvisor-kernel-table`, Package S2).
//!
//! # Rule H1
//! Zero direct OS calls appear here: all backing allocation, read-only private
//! mapping, region release, and dirty-page queries flow strictly through
//! `rvisor_kernel_core::host()`.
//!
//! # Binary format (`RVTB0001`)
//! - **Full snapshot (`SnapshotImageKind::Full`)**: deterministic little-endian
//!   metadata header (magic, version, 64-bit integrity digest,
//!   [`TableSchemaDescriptor`], [`ChunkDirEntry`] directory, per-chunk free-slot
//!   bitmaps, and page-aligned chunk offset table), followed by page-aligned raw
//!   chunk regions (`Header` + every persisted column; never `LockColumn`s).
//!   Because every chunk payload starts at a `page_size`-aligned offset with
//!   exact in-memory element stride, `restore_mapped_base` can map clean chunks
//!   directly via `Host::map_readonly_private` with zero copies and zero private
//!   pages.
//! - **Incremental dirty delta (`SnapshotImageKind::DirtyDelta`)**: carries the
//!   updated [`ChunkDirEntry`] directory and free-slot summary plus ONLY the
//!   dirty 4 KiB pages reported by `Host::dirty_pages` (and `ReplaceZeroed`
//!   chunks for newly allocated or released-and-reallocated chunks so stale base
//!   bytes can never leak across `MADV_DONTNEED` / chunk reuse).

use core::fmt;
use std::collections::{HashMap, HashSet};

use rvisor_kernel_core::{HostError, HostRegion, host};

use crate::storage::MAX_CHUNKS;
use crate::table::{ChunkDirEntry, ChunkState, RETIRED_GEN};

/// Magic header identifying an rvisor columnar table snapshot image (`RVTB0001`).
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"RVTB0001";

/// Dirty-page granularity in bytes (`4 KiB`), matching [`rvisor_kernel_core::Host::dirty_pages`].
pub const SNAPSHOT_PAGE_SIZE: usize = 4096;

/// Fixed byte length of the binary image preamble before the variable-length
/// schema section.
pub const SNAPSHOT_PREAMBLE_LEN: usize = 40;

const DIGEST_FIELD_OFFSET: usize = wire::DIGEST_FIELD_OFFSET;
const METADATA_LEN_FIELD_OFFSET: usize = wire::METADATA_LEN_FIELD_OFFSET;

// ===========================================================================
// Error type
// ===========================================================================

/// Errors returned by table persistence, dirty-page query, and restore APIs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PersistError {
    /// Underlying [`rvisor_kernel_core::Host`] error (`alloc_region`,
    /// `map_readonly_private`, `dirty_pages`, etc.).
    Host(HostError),
    /// Restore was invoked on a table that already contains allocated chunks.
    TargetTableNotEmpty,
    /// Snapshot header magic did not match [`SNAPSHOT_MAGIC`].
    InvalidMagic,
    /// Snapshot image kind tag was unknown or mismatched the requested operation.
    UnsupportedImageKind(u8),
    /// Binary image was truncated, out of bounds, or structurally malformed.
    CorruptImage(&'static str),
    /// Whole-image integrity digest verification failed.
    ChecksumMismatch { expected: u64, actual: u64 },
    /// Incremental delta's recorded `parent_digest` did not match the base or
    /// preceding delta in the chain.
    ParentDigestMismatch { expected: u64, found: u64 },
    /// Snapshot `ObjectKind::KIND_ID` does not match target `Table<K>`.
    KindMismatch { expected: u16, found: u16 },
    /// Snapshot `chunk_shift` does not match target `Table<K>`.
    ChunkShiftMismatch { expected: u32, found: u32 },
    /// Snapshot `schema_version` does not match target `Table<K>` (and no
    /// [`TableSchemaUpgrade`] hook was supplied).
    SchemaVersionMismatch { expected: u32, found: u32 },
    /// Persisted column descriptors do not match target `Table<K>`.
    ColumnSchemaMismatch { detail: String },
    /// Supplied [`TableSchemaUpgrade`] rejected the schema transition or
    /// returned an invalid upgrade plan.
    UnsupportedSchemaUpgrade {
        from_version: u32,
        to_version: u32,
        reason: String,
    },
    /// Base image chunk offset or byte length is incompatible with the host's
    /// page size / `Host::map_readonly_private` alignment requirements.
    IncompatibleBaseAlignment {
        host_page_size: usize,
        offset: u64,
        stored_len: u32,
        expected_len: usize,
    },
    /// Column cannot be mapped directly via `Host::map_readonly_private`
    /// because its in-memory layout has internal padding or incompatible
    /// endianness (`direct_map_compatible == false`).
    ColumnNotDirectMappable { column_name: String },
    /// Snapshot `initial_generation` does not match the target `Table<K>`.
    InitialGenerationMismatch { expected: u32, found: u32 },
    /// A column's protecting lock was held exclusively by a writer during a
    /// safe `&self` snapshot read (`dump_full`, `dump_dirty_delta*`, or
    /// `dirty_pages_for_snapshot`).
    Busy(&'static str),
    /// A live row of a `PrivateColumn` was still `Running` or `Claimed` (not
    /// parked at a stop-the-world safe point) during a snapshot read.
    NotQuiesced,
}

impl From<HostError> for PersistError {
    #[inline]
    fn from(err: HostError) -> Self {
        Self::Host(err)
    }
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Host(e) => write!(f, "host error during table persistence: {e}"),
            Self::TargetTableNotEmpty => {
                write!(f, "cannot restore snapshot into a non-empty Table")
            }
            Self::InvalidMagic => write!(f, "invalid table snapshot magic header"),
            Self::UnsupportedImageKind(k) => write!(f, "unsupported snapshot image kind ({k})"),
            Self::CorruptImage(msg) => write!(f, "corrupt table snapshot image: {msg}"),
            Self::ChecksumMismatch { expected, actual } => write!(
                f,
                "table snapshot checksum mismatch (expected {expected:#018x}, computed {actual:#018x})"
            ),
            Self::ParentDigestMismatch { expected, found } => write!(
                f,
                "delta parent digest mismatch (expected {expected:#018x}, found {found:#018x})"
            ),
            Self::KindMismatch { expected, found } => write!(
                f,
                "table kind mismatch (target kind_id={expected}, snapshot kind_id={found})"
            ),
            Self::ChunkShiftMismatch { expected, found } => write!(
                f,
                "table chunk_shift mismatch (target={expected}, snapshot={found})"
            ),
            Self::SchemaVersionMismatch { expected, found } => write!(
                f,
                "table schema_version mismatch (target={expected}, snapshot={found})"
            ),
            Self::ColumnSchemaMismatch { detail } => {
                write!(f, "table column schema mismatch: {detail}")
            }
            Self::UnsupportedSchemaUpgrade {
                from_version,
                to_version,
                reason,
            } => write!(
                f,
                "unsupported schema upgrade v{from_version} -> v{to_version}: {reason}"
            ),
            Self::IncompatibleBaseAlignment {
                host_page_size,
                offset,
                stored_len,
                expected_len,
            } => write!(
                f,
                "base image alignment incompatible with host page size {host_page_size} \
                 (offset={offset:#x}, stored_len={stored_len}, expected_len={expected_len})"
            ),
            Self::ColumnNotDirectMappable { column_name } => write!(
                f,
                "column `{column_name}` is not direct-mappable via Host::map_readonly_private"
            ),
            Self::InitialGenerationMismatch { expected, found } => write!(
                f,
                "table initial_generation mismatch (target={expected}, snapshot={found})"
            ),
            Self::Busy(reason) => write!(f, "table busy during snapshot read: {reason}"),
            Self::NotQuiesced => write!(
                f,
                "table private column row is not parked/quiesced during snapshot read"
            ),
        }
    }
}

impl std::error::Error for PersistError {}

// ===========================================================================
// Column classification & schema descriptors
// ===========================================================================

/// Classification of every column kind attached to a [`crate::Table<K>`].
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub enum ColumnKind {
    /// Built-in 4-byte generation-only [`crate::Header`] column.
    Header = 0,
    /// Lock-free [`crate::AtomicColumn`].
    Atomic = 1,
    /// Lock-protected [`crate::GuardedColumn`].
    Guarded = 2,
    /// Container-owned [`crate::ContainerGuardedColumn`].
    ContainerGuarded = 3,
    /// Either-or-both [`crate::DualGuardedColumn`].
    DualGuarded = 4,
    /// Container ownership [`crate::OwnerColumn`].
    Owner = 5,
    /// Task-private [`crate::OwnershipColumn`] (`Running`/`Parked`/`Claimed`).
    Ownership = 6,
    /// Task-private [`crate::PrivateColumn`].
    Private = 7,
    /// Immutable-after-publish [`crate::FrozenColumn`].
    Frozen = 8,
    /// Dense 4-byte per-row [`crate::LockColumn`] — **never persisted**.
    LockDense = 9,
    /// Cache-line-padded 64-byte per-row [`crate::LockColumn`] — **never persisted**.
    LockPadded = 10,
}

impl ColumnKind {
    /// Returns `true` if columns of this kind are persisted in snapshots.
    ///
    /// [`ColumnKind::LockDense`] and [`ColumnKind::LockPadded`] always return `false`.
    #[inline]
    pub const fn is_persisted(self) -> bool {
        !matches!(self, Self::LockDense | Self::LockPadded)
    }

    /// Returns `true` if this kind is a per-row lock column.
    #[inline]
    pub const fn is_lock(self) -> bool {
        matches!(self, Self::LockDense | Self::LockPadded)
    }

    #[inline]
    pub(crate) fn from_u8(v: u8) -> Result<Self, PersistError> {
        match v {
            0 => Ok(Self::Header),
            1 => Ok(Self::Atomic),
            2 => Ok(Self::Guarded),
            3 => Ok(Self::ContainerGuarded),
            4 => Ok(Self::DualGuarded),
            5 => Ok(Self::Owner),
            6 => Ok(Self::Ownership),
            7 => Ok(Self::Private),
            8 => Ok(Self::Frozen),
            9 => Ok(Self::LockDense),
            10 => Ok(Self::LockPadded),
            _ => Err(PersistError::CorruptImage("unknown ColumnKind tag")),
        }
    }
}

/// Optional explicit metadata supplied when attaching a named column to a
/// [`crate::Table<K>`].
///
/// Accepts `&str` or `String` directly via [`From`], or can be customized with
/// [`ColumnSpec::with_id`] and [`ColumnSpec::with_version`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnSpec {
    pub name: String,
    pub id: Option<u32>,
    pub schema_version: Option<u32>,
}

impl ColumnSpec {
    /// Construct a column specification with `name`, auto-assigned ID, and the
    /// owning table's `schema_version`.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            id: None,
            schema_version: None,
        }
    }

    /// Override the numeric column ID.
    pub fn with_id(mut self, id: u32) -> Self {
        self.id = Some(id);
        self
    }

    /// Override the per-column schema version.
    pub fn with_version(mut self, schema_version: u32) -> Self {
        self.schema_version = Some(schema_version);
        self
    }
}

impl From<&str> for ColumnSpec {
    fn from(name: &str) -> Self {
        Self::new(name)
    }
}

impl From<String> for ColumnSpec {
    fn from(name: String) -> Self {
        Self::new(name)
    }
}

/// Deterministic persistence descriptor carried by every column registered on a
/// [`crate::Table<K>`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnDescriptor {
    /// Deterministic numeric column identifier within its table.
    pub column_id: u32,
    /// Human-readable stable column name (used by schema descriptors and
    /// upgrade steps).
    pub name: String,
    /// Column access/synchronization kind.
    pub kind: ColumnKind,
    /// Deterministic serialized row width in bytes (`PLAIN_SIZE`).
    pub elem_size: u32,
    /// In-memory row stride in bytes (`size_of::<T>()`, e.g., `64` for
    /// `CachePadded<AtomicU32>`).
    pub elem_stride: u32,
    /// Column schema version.
    pub schema_version: u32,
    /// Whether this column is persisted in table snapshots (`false` for all
    /// [`crate::LockColumn`]s).
    pub persisted: bool,
    /// Whether placing `elem_size` LE bytes at offset `0` of a zeroed
    /// `elem_stride` slot is bit-identical to in-memory layout (eligible for
    /// zero-copy `Host::map_readonly_private`).
    pub direct_map_compatible: bool,
}

impl ColumnDescriptor {
    /// Built-in descriptor for a table's 4-byte generation [`crate::Header`]
    /// column.
    pub fn header(schema_version: u32) -> Self {
        Self {
            column_id: 0,
            name: "__header".to_owned(),
            kind: ColumnKind::Header,
            elem_size: 4,
            elem_stride: 4,
            schema_version,
            persisted: true,
            direct_map_compatible: cfg!(target_endian = "little"),
        }
    }
}

/// Table-level schema descriptor embedded in every snapshot and exposed to
/// `rvisor-warden-snapshot` (`S1` / `X1`) for version validation and schema
/// upgrade steps.
///
/// Only persisted columns appear in [`Self::columns`] — [`crate::LockColumn`]s
/// are never persisted and never form part of snapshot schema.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSchemaDescriptor {
    /// [`rvisor_kernel_core::ObjectKind::KIND_ID`].
    pub kind_id: u16,
    /// [`rvisor_kernel_core::ObjectKind::NAME`].
    pub kind_name: String,
    /// Table schema version (default `1`).
    pub schema_version: u32,
    /// `log2(slots_per_chunk)`.
    pub chunk_shift: u32,
    /// Built-in generation-only [`crate::Header`] column descriptor.
    pub header: ColumnDescriptor,
    /// Persisted attached data columns in deterministic registration order.
    /// Never includes [`crate::LockColumn`]s.
    pub columns: Vec<ColumnDescriptor>,
}

impl TableSchemaDescriptor {
    /// Slots per chunk (`1 << chunk_shift`).
    #[inline]
    pub const fn chunk_len(&self) -> usize {
        1usize << self.chunk_shift
    }

    /// Look up a persisted column descriptor by `name`.
    pub fn column_by_name(&self, name: &str) -> Option<&ColumnDescriptor> {
        self.columns.iter().find(|c| c.name == name)
    }

    /// Look up a persisted column index in [`Self::columns`] by `name`.
    pub fn column_index_by_name(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    /// Validate that `snapshot` matches `self` (target) with exact schema
    /// equality (same kind, chunk_shift, schema_version, and every persisted
    /// column descriptor).
    pub fn validate_exact_match(&self, snapshot: &Self) -> Result<(), PersistError> {
        if self.kind_id != snapshot.kind_id {
            return Err(PersistError::KindMismatch {
                expected: self.kind_id,
                found: snapshot.kind_id,
            });
        }
        if self.chunk_shift != snapshot.chunk_shift {
            return Err(PersistError::ChunkShiftMismatch {
                expected: self.chunk_shift,
                found: snapshot.chunk_shift,
            });
        }
        if self.schema_version != snapshot.schema_version {
            return Err(PersistError::SchemaVersionMismatch {
                expected: self.schema_version,
                found: snapshot.schema_version,
            });
        }
        if self.columns.len() != snapshot.columns.len() {
            return Err(PersistError::ColumnSchemaMismatch {
                detail: format!(
                    "expected {} persisted columns, snapshot has {}",
                    self.columns.len(),
                    snapshot.columns.len()
                ),
            });
        }
        for (idx, (expected, found)) in self.columns.iter().zip(&snapshot.columns).enumerate() {
            if expected.name != found.name
                || expected.kind != found.kind
                || expected.elem_size != found.elem_size
                || expected.elem_stride != found.elem_stride
                || expected.schema_version != found.schema_version
            {
                return Err(PersistError::ColumnSchemaMismatch {
                    detail: format!(
                        "column #{idx} mismatch: expected ({}, {:?}, size={}, stride={}, v{}), \
                         found ({}, {:?}, size={}, stride={}, v{})",
                        expected.name,
                        expected.kind,
                        expected.elem_size,
                        expected.elem_stride,
                        expected.schema_version,
                        found.name,
                        found.kind,
                        found.elem_size,
                        found.elem_stride,
                        found.schema_version
                    ),
                });
            }
        }
        Ok(())
    }
}

// ===========================================================================
// Dirty-page query & free-slot snapshot types
// ===========================================================================

/// One dirty 4 KiB page captured from a table's `Header` or persisted column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DirtyPageSlice {
    /// Chunk index within the table (`0..MAX_CHUNKS`).
    pub chunk_idx: usize,
    /// Byte offset of this 4 KiB page within the chunk (always a multiple of
    /// [`SNAPSHOT_PAGE_SIZE`]).
    pub page_offset: usize,
    /// Exact deterministic 4 KiB page bytes.
    pub bytes: Vec<u8>,
}

/// Dirty 4 KiB pages discovered for one persisted column.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ColumnDirtyPages {
    pub descriptor: ColumnDescriptor,
    pub pages: Vec<DirtyPageSlice>,
}

/// Deterministic free-slot state for one `Present` chunk, derived from
/// [`crate::Header`] generation parity (`gen % 2 == 0 && gen < RETIRED_GEN`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkFreeState {
    pub chunk_idx: usize,
    pub live_count: u32,
    pub retired_count: u32,
    pub free_count: u32,
    /// Bitset of reusable free slots in this chunk (`bit (slot % 64)` of
    /// `free_bitmap[slot / 64]` is `1` iff `slot` is free and `< RETIRED_GEN`).
    pub free_bitmap: Vec<u64>,
}

impl ChunkFreeState {
    /// Returns `true` if `slot_in_chunk` is marked free in this chunk's bitmap.
    #[inline]
    pub fn is_free(&self, slot_in_chunk: usize) -> bool {
        let word = slot_in_chunk / 64;
        let bit = slot_in_chunk % 64;
        self.free_bitmap
            .get(word)
            .is_some_and(|w| (w & (1u64 << bit)) != 0)
    }
}

/// Complete result of [`crate::Table::dirty_pages_for_snapshot`]: dirty 4 KiB
/// pages for the `Header` and every persisted column (never `LockColumn`s),
/// plus the exact [`ChunkDirEntry`] directory and per-chunk free-slot bitmaps.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableDirtySnapshot {
    pub schema: TableSchemaDescriptor,
    pub chunk_directory: Vec<ChunkDirEntry>,
    pub chunk_free_state: Vec<ChunkFreeState>,
    pub header_dirty_pages: Vec<DirtyPageSlice>,
    pub column_dirty_pages: Vec<ColumnDirtyPages>,
}

impl TableDirtySnapshot {
    /// Total dirty 4 KiB pages across `Header` and all persisted columns.
    pub fn total_dirty_pages(&self) -> usize {
        self.header_dirty_pages.len()
            + self
                .column_dirty_pages
                .iter()
                .map(|c| c.pages.len())
                .sum::<usize>()
    }

    /// Look up dirty pages for a persisted column by `name`.
    pub fn column_dirty_by_name(&self, name: &str) -> Option<&[DirtyPageSlice]> {
        self.column_dirty_pages
            .iter()
            .find(|c| c.descriptor.name == name)
            .map(|c| c.pages.as_slice())
    }

    /// Serialize the chunk directory + per-chunk free-slot state deterministically.
    pub fn serialize_directory_and_free_state(&self) -> Vec<u8> {
        let mut out = Vec::new();
        encode_chunk_directory(&mut out, &self.chunk_directory);
        encode_chunk_free_state(&mut out, &self.chunk_free_state);
        out
    }
}

// ===========================================================================
// Snapshot inspection & base-layout metadata
// ===========================================================================

/// Kind of binary table snapshot image.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum SnapshotImageKind {
    /// Complete page-aligned table image (usable directly with
    /// [`crate::Table::restore_full`] or [`crate::Table::restore_mapped_base`]).
    Full = 1,
    /// Incremental/base-relative dirty-page delta image.
    DirtyDelta = 2,
}

impl SnapshotImageKind {
    #[inline]
    fn from_u8(v: u8) -> Result<Self, PersistError> {
        match v {
            1 => Ok(Self::Full),
            2 => Ok(Self::DirtyDelta),
            other => Err(PersistError::UnsupportedImageKind(other)),
        }
    }
}

/// How a delta chunk record applies to the target chunk during restore.
#[repr(u8)]
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum DeltaChunkMode {
    /// Chunk descends from base or prior delta: keep existing pages and
    /// overwrite only the listed dirty 4 KiB pages.
    OverlayExisting = 0,
    /// Chunk was newly allocated (or released and re-allocated) since baseline:
    /// discard any prior/base mapping, allocate a fresh zero-initialized
    /// anonymous chunk, and write the listed pages (prevents stale base bytes
    /// from leaking on chunk reuse).
    ReplaceZeroed = 1,
}

impl DeltaChunkMode {
    #[inline]
    fn from_u8(v: u8) -> Result<Self, PersistError> {
        match v {
            0 => Ok(Self::OverlayExisting),
            1 => Ok(Self::ReplaceZeroed),
            _ => Err(PersistError::CorruptImage("invalid DeltaChunkMode tag")),
        }
    }
}

/// Parsed metadata header of a full or delta table snapshot image.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableSnapshotInfo {
    pub image_kind: SnapshotImageKind,
    pub page_size: u32,
    pub dirty_page_size: u32,
    /// Deterministic 64-bit FNV-1a integrity digest over the full binary image.
    pub image_digest: u64,
    /// Digest of the base or parent snapshot (`0` for full snapshots or
    /// unchained deltas).
    pub parent_digest: u64,
    /// Byte length of the metadata header section (before page-aligned chunk
    /// payloads in a `Full` image).
    pub metadata_len: u32,
    pub schema: TableSchemaDescriptor,
    pub initial_generation: u32,
    pub retired_total: u64,
    pub chunk_directory: Vec<ChunkDirEntry>,
    pub chunk_free_state: Vec<ChunkFreeState>,
}

/// Page-aligned file placement of one `Present` chunk inside a `Full` snapshot
/// image (for zero-copy `Host::map_readonly_private`).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BaseChunkPlacement {
    pub chunk_idx: usize,
    pub header_offset: u64,
    pub header_len: u32,
    /// `(file_offset, byte_len)` for each persisted column in
    /// `info.schema.columns` order.
    pub column_offsets: Vec<(u64, u32)>,
}

/// Parsed metadata + chunk placement table of a `Full` table snapshot, used by
/// [`crate::Table::restore_mapped_base`] so `rvisor-warden-snapshot` (`S1`) can
/// lazily map chunks via `Host::map_readonly_private` without copying chunk
/// payloads into RAM.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TableBaseLayout {
    pub info: TableSnapshotInfo,
    pub chunks: Vec<BaseChunkPlacement>,
}

impl TableBaseLayout {
    /// Look up the page-aligned placement of `chunk_idx` in the base image.
    pub fn placement(&self, chunk_idx: usize) -> Option<&BaseChunkPlacement> {
        self.chunks
            .binary_search_by_key(&chunk_idx, |p| p.chunk_idx)
            .ok()
            .map(|pos| &self.chunks[pos])
    }
}

/// Inspect a full or delta snapshot image header (verifying magic and whole-image
/// integrity checksum) without allocating any table chunks.
pub fn inspect_snapshot(bytes: &[u8]) -> Result<TableSnapshotInfo, PersistError> {
    let _ = verify_image_digest(bytes)?;
    let mut r = Reader::new(bytes);
    decode_snapshot_info(&mut r)
}

/// Parse a complete `Full` snapshot image into a [`TableBaseLayout`] (verifying
/// whole-image integrity checksum and that every chunk placement lies within
/// `full_bytes`).
pub fn parse_base_layout(full_bytes: &[u8]) -> Result<TableBaseLayout, PersistError> {
    let _ = verify_image_digest(full_bytes)?;
    let layout = parse_base_layout_inner(full_bytes)?;
    // Verify every recorded chunk placement lies strictly inside `full_bytes`.
    let total_len = full_bytes.len() as u64;
    for placement in &layout.chunks {
        let hdr_end = placement
            .header_offset
            .checked_add(placement.header_len as u64)
            .ok_or(PersistError::CorruptImage("header offset overflow"))?;
        if hdr_end > total_len {
            return Err(PersistError::CorruptImage(
                "header chunk extends past end of full snapshot",
            ));
        }
        for &(col_off, col_len) in &placement.column_offsets {
            let col_end = col_off
                .checked_add(col_len as u64)
                .ok_or(PersistError::CorruptImage("column offset overflow"))?;
            if col_end > total_len {
                return Err(PersistError::CorruptImage(
                    "column chunk extends past end of full snapshot",
                ));
            }
        }
    }
    Ok(layout)
}

/// Parse ONLY the metadata header prefix of a `Full` snapshot into a
/// [`TableBaseLayout`] (for `S1` when mapping large verified blob files via
/// `Host::map_readonly_private` without reading the full file into memory).
///
/// Note: because only the metadata prefix is supplied, whole-file checksum
/// verification is skipped (the pager/blob store verifies blob leaf digests).
pub fn parse_base_layout_header_only(header_bytes: &[u8]) -> Result<TableBaseLayout, PersistError> {
    parse_base_layout_inner(header_bytes)
}

fn parse_base_layout_inner(bytes: &[u8]) -> Result<TableBaseLayout, PersistError> {
    let mut r = Reader::new(bytes);
    let info = decode_snapshot_info(&mut r)?;
    if info.image_kind != SnapshotImageKind::Full {
        return Err(PersistError::UnsupportedImageKind(info.image_kind as u8));
    }
    let meta_len = info.metadata_len as usize;
    if meta_len < SNAPSHOT_PREAMBLE_LEN || meta_len > bytes.len() {
        return Err(PersistError::CorruptImage(
            "full snapshot metadata_len out of bounds",
        ));
    }
    let page_size = info.page_size as u64;
    let data_start = checked_align_up(meta_len, info.page_size as usize).ok_or(
        PersistError::CorruptImage("metadata_len alignment overflow"),
    )? as u64;
    let chunk_len = info.schema.chunk_len() as u64;
    let min_hdr_bytes = chunk_len
        .checked_mul(4)
        .ok_or(PersistError::CorruptImage("header chunk size overflow"))?;

    let col_count = info.schema.columns.len();
    let record_bytes = col_count
        .checked_mul(12)
        .and_then(|v| v.checked_add(16))
        .ok_or(PersistError::CorruptImage("placement record size overflow"))?;
    let present_count = r.read_u32()? as usize;
    if present_count > info.chunk_directory.len() || present_count > r.remaining() / record_bytes {
        return Err(PersistError::CorruptImage(
            "present_chunk_count exceeds chunk_directory or remaining bytes",
        ));
    }
    let mut chunks = Vec::with_capacity(present_count);
    let mut prev_idx: Option<usize> = None;
    for _ in 0..present_count {
        let chunk_idx = r.read_u32()? as usize;
        if let Some(prev) = prev_idx
            && chunk_idx <= prev
        {
            return Err(PersistError::CorruptImage(
                "base chunk placements are not strictly ascending",
            ));
        }
        prev_idx = Some(chunk_idx);
        if info
            .chunk_directory
            .get(chunk_idx)
            .is_none_or(|e| e.state != ChunkState::Present)
        {
            return Err(PersistError::CorruptImage(
                "base chunk placement references non-Present directory entry",
            ));
        }
        let header_offset = r.read_u64()?;
        let header_len = r.read_u32()?;
        if header_offset < data_start
            || !header_offset.is_multiple_of(page_size)
            || header_len == 0
            || (header_len as u64) < min_hdr_bytes
            || !(header_len as u64).is_multiple_of(page_size)
            || header_offset.checked_add(header_len as u64).is_none()
        {
            return Err(PersistError::CorruptImage(
                "invalid, overflowing, overlapping, undersized, or unaligned header chunk placement in base image",
            ));
        }
        let mut column_offsets = Vec::with_capacity(col_count);
        for col_desc in &info.schema.columns {
            let col_off = r.read_u64()?;
            let col_len = r.read_u32()?;
            let min_col_bytes = chunk_len
                .checked_mul(col_desc.elem_stride as u64)
                .ok_or(PersistError::CorruptImage("column chunk size overflow"))?;
            if col_off < data_start
                || !col_off.is_multiple_of(page_size)
                || col_len == 0
                || (col_len as u64) < min_col_bytes
                || !(col_len as u64).is_multiple_of(page_size)
                || col_off.checked_add(col_len as u64).is_none()
            {
                return Err(PersistError::CorruptImage(
                    "invalid, overflowing, overlapping, undersized, or unaligned column chunk placement in base image",
                ));
            }
            column_offsets.push((col_off, col_len));
        }
        chunks.push(BaseChunkPlacement {
            chunk_idx,
            header_offset,
            header_len,
            column_offsets,
        });
    }
    if r.pos != meta_len {
        return Err(PersistError::CorruptImage(
            "full snapshot metadata_len does not match decoded metadata end",
        ));
    }
    // Verify every Present entry in chunk_directory has a placement.
    let dir_present = info
        .chunk_directory
        .iter()
        .filter(|e| e.state == ChunkState::Present)
        .count();
    if dir_present != chunks.len() {
        return Err(PersistError::CorruptImage(
            "Present directory entries do not match base chunk placements",
        ));
    }
    Ok(TableBaseLayout { info, chunks })
}

// ===========================================================================
// Schema Upgrade Hooks (for S1 / X1)
// ===========================================================================

pub(crate) struct SourceChunkCol<'a> {
    pub(crate) elem_size: usize,
    pub(crate) elem_stride: usize,
    pub(crate) bytes: &'a [u8],
}

/// Zero-allocation view of one source row's serialized bytes across all source
/// persisted columns, passed to [`TableSchemaUpgrade::transform_row`].
pub struct SourceRowView<'a> {
    source_schema: &'a TableSchemaDescriptor,
    row_index: u32,
    generation: u32,
    cols: &'a [SourceChunkCol<'a>],
    slot_in_chunk: usize,
}

impl<'a> SourceRowView<'a> {
    pub(crate) fn new(
        source_schema: &'a TableSchemaDescriptor,
        row_index: u32,
        generation: u32,
        cols: &'a [SourceChunkCol<'a>],
        slot_in_chunk: usize,
    ) -> Self {
        Self {
            source_schema,
            row_index,
            generation,
            cols,
            slot_in_chunk,
        }
    }

    /// Global row index (`(chunk_idx << chunk_shift) + slot_in_chunk`).
    #[inline]
    pub fn row_index(&self) -> u32 {
        self.row_index
    }

    /// Raw generation word from `Header[row_index]` (odd = live, even = free).
    #[inline]
    pub fn generation(&self) -> u32 {
        self.generation
    }

    /// Returns `true` if this row is live (odd generation).
    #[inline]
    pub fn is_live(&self) -> bool {
        (self.generation & 1) == 1
    }

    /// Schema descriptor of the snapshot being upgraded from.
    #[inline]
    pub fn source_schema(&self) -> &'a TableSchemaDescriptor {
        self.source_schema
    }

    /// Serialized row bytes (`len == source_schema.columns[idx].elem_size`) for
    /// source column `source_col_idx`.
    #[inline]
    pub fn column_bytes(&self, source_col_idx: usize) -> Option<&'a [u8]> {
        let col = self.cols.get(source_col_idx)?;
        let start = self.slot_in_chunk.checked_mul(col.elem_stride)?;
        let end = start.checked_add(col.elem_size)?;
        col.bytes.get(start..end)
    }

    /// Serialized row bytes for the source persisted column named `name`.
    #[inline]
    pub fn column_bytes_by_name(&self, name: &str) -> Option<&'a [u8]> {
        let idx = self.source_schema.column_index_by_name(name)?;
        self.column_bytes(idx)
    }
}

/// Strategy for restoring one target persisted column during a schema upgrade.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum ColumnUpgradePlan {
    /// Map or copy directly from source column `source_col_idx` (must match
    /// `kind`, `elem_size`, and `elem_stride`). Eligible for zero-copy
    /// `Host::map_readonly_private` in [`crate::Table::restore_mapped_base_with_upgrade`].
    DirectFromSource { source_col_idx: usize },
    /// Initialize every slot of this newly added column to deterministic zeros.
    ZeroDefault,
    /// Invoke [`TableSchemaUpgrade::transform_row`] for every live slot (free
    /// slots remain zero-initialized) to produce the target column's row bytes.
    TransformRow,
}

/// Upgrade hook implemented by `rvisor-warden-snapshot` (`S1`) to inspect an
/// older snapshot's [`TableSchemaDescriptor`] and migrate/transform columns
/// into a newer target table schema during restore.
pub trait TableSchemaUpgrade {
    /// Produce one [`ColumnUpgradePlan`] per target persisted column in
    /// `target.columns` order, or return an error to reject the upgrade.
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError>;

    /// Populate target column `target_col` for one live row from `source_row`.
    ///
    /// Called only for columns whose plan is [`ColumnUpgradePlan::TransformRow`].
    /// `dst` is pre-zeroed and has exact length `target_col.elem_size as usize`.
    fn transform_row(
        &self,
        target_col_idx: usize,
        target_col: &ColumnDescriptor,
        source_row: &SourceRowView<'_>,
        dst: &mut [u8],
    ) -> Result<(), PersistError> {
        let _ = (target_col_idx, target_col, source_row, dst);
        Ok(())
    }
}

/// Built-in schema upgrade policy supporting additive zero-defaulted columns
/// (and optionally ignoring unknown/dropped source columns for canary rollback).
///
/// - Requires matching `kind_id` and `chunk_shift`.
/// - When `allow_drop_unknown_columns == false` (default), requires
///   `source.schema_version <= target.schema_version` and every source column to
///   exist in `target` with matching `(kind, elem_size, elem_stride)`.
/// - When `allow_drop_unknown_columns == true`, unknown source columns are
///   safely ignored (enabling canary rollback per Hazard O:D11.7).
/// - Any target column absent from `source` receives
///   [`ColumnUpgradePlan::ZeroDefault`], while unchanged columns use
///   [`ColumnUpgradePlan::DirectFromSource`] (keeping zero-copy `MAP_PRIVATE`!).
#[derive(Copy, Clone, Debug, Default)]
pub struct AdditiveZeroUpgrade {
    pub allow_drop_unknown_columns: bool,
}

impl AdditiveZeroUpgrade {
    pub const fn new() -> Self {
        Self {
            allow_drop_unknown_columns: false,
        }
    }

    pub const fn with_drop_unknown_columns(mut self, allow: bool) -> Self {
        self.allow_drop_unknown_columns = allow;
        self
    }
}

impl TableSchemaUpgrade for AdditiveZeroUpgrade {
    fn plan(
        &self,
        source: &TableSchemaDescriptor,
        target: &TableSchemaDescriptor,
    ) -> Result<Vec<ColumnUpgradePlan>, PersistError> {
        if source.kind_id != target.kind_id {
            return Err(PersistError::KindMismatch {
                expected: target.kind_id,
                found: source.kind_id,
            });
        }
        if source.chunk_shift != target.chunk_shift {
            return Err(PersistError::ChunkShiftMismatch {
                expected: target.chunk_shift,
                found: source.chunk_shift,
            });
        }
        if !self.allow_drop_unknown_columns && source.schema_version > target.schema_version {
            return Err(PersistError::UnsupportedSchemaUpgrade {
                from_version: source.schema_version,
                to_version: target.schema_version,
                reason: "downgrade not allowed without allow_drop_unknown_columns".to_owned(),
            });
        }

        let mut source_by_name: HashMap<&str, usize> = HashMap::with_capacity(source.columns.len());
        for (idx, col) in source.columns.iter().enumerate() {
            source_by_name.insert(col.name.as_str(), idx);
        }

        if !self.allow_drop_unknown_columns {
            for src_col in &source.columns {
                if target.column_by_name(&src_col.name).is_none() {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "source column `{}` missing from target schema",
                            src_col.name
                        ),
                    });
                }
            }
        }

        let mut plans = Vec::with_capacity(target.columns.len());
        for dst_col in &target.columns {
            if let Some(&src_idx) = source_by_name.get(dst_col.name.as_str()) {
                let src_col = &source.columns[src_idx];
                if src_col.kind != dst_col.kind
                    || src_col.elem_size != dst_col.elem_size
                    || src_col.elem_stride != dst_col.elem_stride
                {
                    return Err(PersistError::UnsupportedSchemaUpgrade {
                        from_version: source.schema_version,
                        to_version: target.schema_version,
                        reason: format!(
                            "column `{}` layout changed (kind/size/stride mismatch); \
                             supply a custom TableSchemaUpgrade",
                            dst_col.name
                        ),
                    });
                }
                plans.push(ColumnUpgradePlan::DirectFromSource {
                    source_col_idx: src_idx,
                });
            } else {
                plans.push(ColumnUpgradePlan::ZeroDefault);
            }
        }
        Ok(plans)
    }
}

// ===========================================================================
// Internal Parsed Delta representation (zero-copy over delta &[u8])
// ===========================================================================

pub(crate) struct ParsedPageRef<'a> {
    pub(crate) page_offset: usize,
    pub(crate) bytes: &'a [u8],
}

pub(crate) struct ParsedColDelta<'a> {
    pub(crate) col_idx: usize,
    pub(crate) pages: Vec<ParsedPageRef<'a>>,
}

pub(crate) struct ParsedChunkDelta<'a> {
    pub(crate) chunk_idx: usize,
    pub(crate) mode: DeltaChunkMode,
    pub(crate) header_pages: Vec<ParsedPageRef<'a>>,
    pub(crate) col_deltas: Vec<ParsedColDelta<'a>>,
}

pub(crate) struct ParsedDelta<'a> {
    pub(crate) info: TableSnapshotInfo,
    pub(crate) chunks: Vec<ParsedChunkDelta<'a>>,
}

impl<'a> ParsedDelta<'a> {
    pub(crate) fn chunk_delta(&self, chunk_idx: usize) -> Option<&ParsedChunkDelta<'a>> {
        self.chunks
            .binary_search_by_key(&chunk_idx, |c| c.chunk_idx)
            .ok()
            .map(|pos| &self.chunks[pos])
    }
}

pub(crate) fn parse_delta<'a>(bytes: &'a [u8]) -> Result<ParsedDelta<'a>, PersistError> {
    let _ = verify_image_digest(bytes)?;
    let mut r = Reader::new(bytes);
    let info = decode_snapshot_info(&mut r)?;
    if info.image_kind != SnapshotImageKind::DirtyDelta {
        return Err(PersistError::UnsupportedImageKind(info.image_kind as u8));
    }
    if r.pos != info.metadata_len as usize {
        return Err(PersistError::CorruptImage(
            "delta metadata_len does not match decoded metadata end",
        ));
    }
    let col_count = info.schema.columns.len();
    const MIN_CHUNK_RECORD_BYTES: usize = 4 + 1 + 4 + 4;
    const DELTA_PAGE_ENTRY_BYTES: usize = 8 + SNAPSHOT_PAGE_SIZE;
    const MIN_COL_DELTA_BYTES: usize = 4 + 4;

    let chunk_record_count = r.read_u32()? as usize;
    if chunk_record_count > info.chunk_directory.len()
        || chunk_record_count > r.remaining() / MIN_CHUNK_RECORD_BYTES
    {
        return Err(PersistError::CorruptImage(
            "delta chunk_record_count exceeds chunk_directory or remaining bytes",
        ));
    }

    let mut chunks = Vec::with_capacity(chunk_record_count);
    let mut prev_chunk: Option<usize> = None;
    for _ in 0..chunk_record_count {
        let chunk_idx = r.read_u32()? as usize;
        if let Some(prev) = prev_chunk
            && chunk_idx <= prev
        {
            return Err(PersistError::CorruptImage(
                "delta chunk records are not strictly ascending",
            ));
        }
        prev_chunk = Some(chunk_idx);
        if info
            .chunk_directory
            .get(chunk_idx)
            .is_none_or(|e| e.state != ChunkState::Present)
        {
            return Err(PersistError::CorruptImage(
                "delta chunk record references non-Present directory entry",
            ));
        }
        let mode = DeltaChunkMode::from_u8(r.read_u8()?)?;

        let hdr_page_count = r.read_u32()? as usize;
        if hdr_page_count > r.remaining() / DELTA_PAGE_ENTRY_BYTES {
            return Err(PersistError::CorruptImage(
                "delta hdr_page_count exceeds remaining bytes",
            ));
        }
        let mut header_pages = Vec::with_capacity(hdr_page_count);
        for _ in 0..hdr_page_count {
            let page_offset = r.read_u32()? as usize;
            let byte_len = r.read_u32()? as usize;
            if !page_offset.is_multiple_of(SNAPSHOT_PAGE_SIZE) || byte_len != SNAPSHOT_PAGE_SIZE {
                return Err(PersistError::CorruptImage(
                    "invalid dirty header page offset or length",
                ));
            }
            let page_bytes = r.read_slice(byte_len)?;
            header_pages.push(ParsedPageRef {
                page_offset,
                bytes: page_bytes,
            });
        }

        let col_delta_count = r.read_u32()? as usize;
        if col_delta_count > col_count || col_delta_count > r.remaining() / MIN_COL_DELTA_BYTES {
            return Err(PersistError::CorruptImage(
                "delta col_delta_count exceeds schema column count or remaining bytes",
            ));
        }
        let mut col_deltas = Vec::with_capacity(col_delta_count);
        let mut prev_col: Option<usize> = None;
        for _ in 0..col_delta_count {
            let col_idx = r.read_u32()? as usize;
            if col_idx >= col_count {
                return Err(PersistError::CorruptImage(
                    "delta col_idx out of schema bounds",
                ));
            }
            if let Some(pc) = prev_col
                && col_idx <= pc
            {
                return Err(PersistError::CorruptImage(
                    "delta column records are not strictly ascending",
                ));
            }
            prev_col = Some(col_idx);
            let page_count = r.read_u32()? as usize;
            if page_count > r.remaining() / DELTA_PAGE_ENTRY_BYTES {
                return Err(PersistError::CorruptImage(
                    "delta page_count exceeds remaining bytes",
                ));
            }
            let mut pages = Vec::with_capacity(page_count);
            for _ in 0..page_count {
                let page_offset = r.read_u32()? as usize;
                let byte_len = r.read_u32()? as usize;
                if !page_offset.is_multiple_of(SNAPSHOT_PAGE_SIZE) || byte_len != SNAPSHOT_PAGE_SIZE
                {
                    return Err(PersistError::CorruptImage(
                        "invalid dirty column page offset or length",
                    ));
                }
                let page_bytes = r.read_slice(byte_len)?;
                pages.push(ParsedPageRef {
                    page_offset,
                    bytes: page_bytes,
                });
            }
            col_deltas.push(ParsedColDelta { col_idx, pages });
        }

        chunks.push(ParsedChunkDelta {
            chunk_idx,
            mode,
            header_pages,
            col_deltas,
        });
    }

    if r.remaining() != 0 {
        return Err(PersistError::CorruptImage(
            "unexpected trailing bytes in delta snapshot",
        ));
    }

    Ok(ParsedDelta { info, chunks })
}

// ===========================================================================
// Dirty-page query helper via Host::dirty_pages (Rule H1)
// ===========================================================================

/// Query dirty 4 KiB pages for a single `HostRegion` using
/// `rvisor_kernel_core::host().dirty_pages(...)` and serialize only the dirty
/// pages via `dump_page(page_offset, dst_4k)`.
///
/// # Soundness
/// `host().dirty_pages(...)` only passes `(region.id, 0, page_count, &mut bitmap)`
/// to the host implementation (which inspects OS page-table metadata on
/// `(region.base, region.len)` without ever forming `&T` over `UnsafeCell<T>`
/// in Rust). Untouched regions (`dirty_count == 0`) return immediately without
/// reading any page of the region, preserving lazy CoW sharing. For any dirty
/// page, `dump_page` performs synchronized snapshot reads (acquiring required
/// non-blocking read locks / ownership claims and returning `Err(PersistError::Busy)`
/// or `Err(PersistError::NotQuiesced)` if a concurrent writer holds the slot).
pub(crate) fn query_region_dirty_pages(
    region: HostRegion,
    base_page_offset: usize,
    chunk_idx: usize,
    mut dump_page: impl FnMut(usize, &mut [u8]) -> Result<(), PersistError>,
) -> Result<Vec<DirtyPageSlice>, PersistError> {
    if !region.len.is_multiple_of(SNAPSHOT_PAGE_SIZE) {
        return Err(PersistError::Host(HostError::InvalidArgument));
    }
    let page_count = region.len / SNAPSHOT_PAGE_SIZE;
    if page_count == 0 {
        return Ok(Vec::new());
    }
    let mut bitmap = vec![0u64; page_count.div_ceil(64)];
    let dirty_count = host().dirty_pages(region.id, base_page_offset, page_count, &mut bitmap)?;
    if dirty_count == 0 {
        return Ok(Vec::new());
    }
    let mut out = Vec::with_capacity(dirty_count);
    for (word_idx, &word) in bitmap.iter().enumerate() {
        let mut w = word;
        while w != 0 {
            let bit = w.trailing_zeros() as usize;
            let page_idx = word_idx * 64 + bit;
            if page_idx >= page_count {
                break;
            }
            let page_offset = page_idx * SNAPSHOT_PAGE_SIZE;
            let mut bytes = vec![0u8; SNAPSHOT_PAGE_SIZE];
            dump_page(page_offset, &mut bytes)?;
            out.push(DirtyPageSlice {
                chunk_idx,
                page_offset,
                bytes,
            });
            w &= w - 1;
        }
    }
    Ok(out)
}

// ===========================================================================
// Binary encoding helpers (Full & DirtyDelta)
// ===========================================================================

pub(crate) struct FullChunkInput<'a> {
    pub(crate) chunk_idx: usize,
    pub(crate) header_bytes: Vec<u8>,
    pub(crate) column_bytes: Vec<Vec<u8>>,
    pub(crate) _marker: core::marker::PhantomData<&'a ()>,
}

pub(crate) struct DeltaChunkInput {
    pub(crate) chunk_idx: usize,
    pub(crate) mode: DeltaChunkMode,
    pub(crate) header_pages: Vec<DirtyPageSlice>,
    /// `(persisted_col_idx, pages)` in strictly ascending `persisted_col_idx` order.
    pub(crate) col_deltas: Vec<(usize, Vec<DirtyPageSlice>)>,
}

pub(crate) fn encode_full_image(
    page_size: u32,
    schema: &TableSchemaDescriptor,
    initial_generation: u32,
    retired_total: u64,
    chunk_directory: &[ChunkDirEntry],
    chunk_free_state: &[ChunkFreeState],
    chunks: &[FullChunkInput<'_>],
) -> Vec<u8> {
    let ps = page_size as usize;
    debug_assert!(ps >= SNAPSHOT_PAGE_SIZE && ps.is_power_of_two());

    let mut out = Vec::new();
    write_preamble(&mut out, SnapshotImageKind::Full, page_size, 0);
    encode_schema(&mut out, schema);
    out.extend_from_slice(&initial_generation.to_le_bytes());
    out.extend_from_slice(&retired_total.to_le_bytes());
    encode_chunk_directory(&mut out, chunk_directory);
    encode_chunk_free_state(&mut out, chunk_free_state);

    // Precompute exact placement table size so data_start is known in one pass.
    let col_count = schema.columns.len();
    let per_chunk_placement = col_count
        .checked_mul(12)
        .and_then(|v| v.checked_add(16))
        .expect("placement table row overflow");
    let placement_table_len = chunks
        .len()
        .checked_mul(per_chunk_placement)
        .and_then(|v| v.checked_add(4))
        .expect("placement table length overflow");
    let metadata_end = out
        .len()
        .checked_add(placement_table_len)
        .expect("snapshot metadata length overflow");
    let data_start = align_up(metadata_end, ps);

    // Write placement table.
    out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
    let mut cursor = data_start as u64;
    for chunk in chunks {
        debug_assert!(chunk.header_bytes.len().is_multiple_of(ps));
        debug_assert_eq!(chunk.column_bytes.len(), col_count);
        out.extend_from_slice(&(chunk.chunk_idx as u32).to_le_bytes());
        out.extend_from_slice(&cursor.to_le_bytes());
        out.extend_from_slice(&(chunk.header_bytes.len() as u32).to_le_bytes());
        cursor = cursor
            .checked_add(chunk.header_bytes.len() as u64)
            .expect("snapshot image offset overflow");
        for col_buf in &chunk.column_bytes {
            debug_assert!(col_buf.len().is_multiple_of(ps));
            out.extend_from_slice(&cursor.to_le_bytes());
            out.extend_from_slice(&(col_buf.len() as u32).to_le_bytes());
            cursor = cursor
                .checked_add(col_buf.len() as u64)
                .expect("snapshot image offset overflow");
        }
    }
    debug_assert_eq!(out.len(), metadata_end);

    // Record exact metadata_len in preamble.
    let meta_len_u32 = u32::try_from(metadata_end).expect("snapshot metadata exceeds u32::MAX");
    out[METADATA_LEN_FIELD_OFFSET..METADATA_LEN_FIELD_OFFSET + 4]
        .copy_from_slice(&meta_len_u32.to_le_bytes());

    // Zero-pad up to `data_start` (page-aligned!).
    out.resize(data_start, 0);

    // Append page-aligned chunk payloads.
    for chunk in chunks {
        out.extend_from_slice(&chunk.header_bytes);
        for col_buf in &chunk.column_bytes {
            out.extend_from_slice(col_buf);
        }
    }

    let _ = finalize_image_digest(&mut out);
    out
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn encode_delta_image(
    page_size: u32,
    parent_digest: u64,
    schema: &TableSchemaDescriptor,
    initial_generation: u32,
    retired_total: u64,
    chunk_directory: &[ChunkDirEntry],
    chunk_free_state: &[ChunkFreeState],
    chunk_deltas: &[DeltaChunkInput],
) -> Vec<u8> {
    let mut out = Vec::new();
    write_preamble(
        &mut out,
        SnapshotImageKind::DirtyDelta,
        page_size,
        parent_digest,
    );
    encode_schema(&mut out, schema);
    out.extend_from_slice(&initial_generation.to_le_bytes());
    out.extend_from_slice(&retired_total.to_le_bytes());
    encode_chunk_directory(&mut out, chunk_directory);
    encode_chunk_free_state(&mut out, chunk_free_state);

    let meta_len_u32 = u32::try_from(out.len()).expect("delta metadata exceeds u32::MAX");
    out[METADATA_LEN_FIELD_OFFSET..METADATA_LEN_FIELD_OFFSET + 4]
        .copy_from_slice(&meta_len_u32.to_le_bytes());

    out.extend_from_slice(&(chunk_deltas.len() as u32).to_le_bytes());
    for cd in chunk_deltas {
        out.extend_from_slice(&(cd.chunk_idx as u32).to_le_bytes());
        out.push(cd.mode as u8);
        out.extend_from_slice(&(cd.header_pages.len() as u32).to_le_bytes());
        for p in &cd.header_pages {
            debug_assert_eq!(p.bytes.len(), SNAPSHOT_PAGE_SIZE);
            out.extend_from_slice(&(p.page_offset as u32).to_le_bytes());
            out.extend_from_slice(&(p.bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(&p.bytes);
        }
        out.extend_from_slice(&(cd.col_deltas.len() as u32).to_le_bytes());
        for (col_idx, pages) in &cd.col_deltas {
            out.extend_from_slice(&(*col_idx as u32).to_le_bytes());
            out.extend_from_slice(&(pages.len() as u32).to_le_bytes());
            for p in pages {
                debug_assert_eq!(p.bytes.len(), SNAPSHOT_PAGE_SIZE);
                out.extend_from_slice(&(p.page_offset as u32).to_le_bytes());
                out.extend_from_slice(&(p.bytes.len() as u32).to_le_bytes());
                out.extend_from_slice(&p.bytes);
            }
        }
    }

    let _ = finalize_image_digest(&mut out);
    out
}

fn write_preamble(out: &mut Vec<u8>, kind: SnapshotImageKind, page_size: u32, parent_digest: u64) {
    wire::write_preamble(out, kind, page_size, parent_digest);
}

fn encode_schema(out: &mut Vec<u8>, schema: &TableSchemaDescriptor) {
    wire::encode_schema(out, schema).expect("in-memory table schema exceeds RVTB0001 wire limits");
}

fn encode_chunk_directory(out: &mut Vec<u8>, dir: &[ChunkDirEntry]) {
    wire::encode_chunk_directory(out, dir)
        .expect("in-memory chunk directory exceeds RVTB0001 wire limits");
}

fn encode_chunk_free_state(out: &mut Vec<u8>, free_states: &[ChunkFreeState]) {
    wire::encode_chunk_free_state(out, free_states)
        .expect("in-memory chunk free state exceeds RVTB0001 wire limits");
}

// ===========================================================================
// Binary decoding helpers
// ===========================================================================

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_slice(&mut self, len: usize) -> Result<&'a [u8], PersistError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(PersistError::CorruptImage("reader offset overflow"))?;
        if end > self.buf.len() {
            return Err(PersistError::CorruptImage("unexpected EOF"));
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, PersistError> {
        Ok(self.read_slice(1)?[0])
    }

    fn read_u16(&mut self) -> Result<u16, PersistError> {
        let b = self.read_slice(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn read_u32(&mut self) -> Result<u32, PersistError> {
        let b = self.read_slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn read_u64(&mut self) -> Result<u64, PersistError> {
        let b = self.read_slice(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }

    fn read_str(&mut self) -> Result<String, PersistError> {
        let len = self.read_u16()? as usize;
        let bytes = self.read_slice(len)?;
        std::str::from_utf8(bytes)
            .map(str::to_owned)
            .map_err(|_| PersistError::CorruptImage("invalid UTF-8 in schema name"))
    }
}

fn decode_snapshot_info(r: &mut Reader<'_>) -> Result<TableSnapshotInfo, PersistError> {
    let magic = r.read_slice(8)?;
    if magic != SNAPSHOT_MAGIC {
        return Err(PersistError::InvalidMagic);
    }
    let image_kind = SnapshotImageKind::from_u8(r.read_u8()?)?;
    let flags = r.read_u8()?;
    let reserved = r.read_u16()?;
    if flags != 0 || reserved != 0 {
        return Err(PersistError::CorruptImage("non-zero reserved header flags"));
    }
    let page_size = r.read_u32()?;
    if (page_size as usize) < SNAPSHOT_PAGE_SIZE || !page_size.is_power_of_two() {
        return Err(PersistError::CorruptImage("invalid snapshot page_size"));
    }
    let dirty_page_size = r.read_u32()?;
    if dirty_page_size as usize != SNAPSHOT_PAGE_SIZE {
        return Err(PersistError::CorruptImage("unsupported dirty_page_size"));
    }
    let image_digest = r.read_u64()?;
    let parent_digest = r.read_u64()?;
    let metadata_len = r.read_u32()?;

    let schema = decode_schema(r)?;
    let initial_generation = r.read_u32()?;
    if (initial_generation & 1) != 0 || initial_generation > RETIRED_GEN {
        return Err(PersistError::CorruptImage(
            "invalid initial_generation (must be even and <= RETIRED_GEN)",
        ));
    }
    let retired_total = r.read_u64()?;
    let chunk_directory = decode_chunk_directory(r, schema.chunk_len())?;
    let chunk_free_state = decode_chunk_free_state(r, schema.chunk_len(), &chunk_directory)?;

    Ok(TableSnapshotInfo {
        image_kind,
        page_size,
        dirty_page_size,
        image_digest,
        parent_digest,
        metadata_len,
        schema,
        initial_generation,
        retired_total,
        chunk_directory,
        chunk_free_state,
    })
}

fn decode_schema(r: &mut Reader<'_>) -> Result<TableSchemaDescriptor, PersistError> {
    let kind_id = r.read_u16()?;
    let kind_name = r.read_str()?;
    let schema_version = r.read_u32()?;
    let chunk_shift = r.read_u32()?;
    if chunk_shift > 20 {
        return Err(PersistError::CorruptImage("chunk_shift > 20"));
    }
    let header = decode_column_descriptor(r)?;
    if header.kind != ColumnKind::Header
        || !header.persisted
        || header.elem_size != 4
        || header.elem_stride != 4
    {
        return Err(PersistError::CorruptImage("invalid header descriptor"));
    }
    const MIN_COL_DESC_BYTES: usize = 4 + 2 + 1 + 4 + 4 + 4 + 1 + 1;
    let col_count = r.read_u32()? as usize;
    if col_count > 4096 || col_count > r.remaining() / MIN_COL_DESC_BYTES {
        return Err(PersistError::CorruptImage(
            "excessive or truncated schema column count",
        ));
    }
    let mut columns = Vec::with_capacity(col_count);
    let mut seen_names = HashSet::with_capacity(col_count);
    let mut seen_ids = HashSet::with_capacity(col_count);
    for _ in 0..col_count {
        let col = decode_column_descriptor(r)?;
        if !col.persisted || col.kind.is_lock() || col.kind == ColumnKind::Header {
            return Err(PersistError::CorruptImage(
                "non-persisted or invalid column kind inside persisted schema list",
            ));
        }
        if col.name == "__header" || col.column_id == 0 {
            return Err(PersistError::CorruptImage(
                "reserved column name or column_id in persisted schema list",
            ));
        }
        if !seen_names.insert(col.name.clone()) {
            return Err(PersistError::CorruptImage(
                "duplicate column name in snapshot schema",
            ));
        }
        if !seen_ids.insert(col.column_id) {
            return Err(PersistError::CorruptImage(
                "duplicate column_id in snapshot schema",
            ));
        }
        columns.push(col);
    }
    Ok(TableSchemaDescriptor {
        kind_id,
        kind_name,
        schema_version,
        chunk_shift,
        header,
        columns,
    })
}

fn decode_column_descriptor(r: &mut Reader<'_>) -> Result<ColumnDescriptor, PersistError> {
    let column_id = r.read_u32()?;
    let name = r.read_str()?;
    let kind = ColumnKind::from_u8(r.read_u8()?)?;
    let elem_size = r.read_u32()?;
    let elem_stride = r.read_u32()?;
    let schema_version = r.read_u32()?;
    let persisted = match r.read_u8()? {
        0 => false,
        1 => true,
        _ => return Err(PersistError::CorruptImage("invalid persisted bool byte")),
    };
    let direct_map_compatible = match r.read_u8()? {
        0 => false,
        1 => true,
        _ => {
            return Err(PersistError::CorruptImage(
                "invalid direct_map_compatible bool byte",
            ));
        }
    };
    if elem_size > elem_stride {
        return Err(PersistError::CorruptImage("elem_size > elem_stride"));
    }
    Ok(ColumnDescriptor {
        column_id,
        name,
        kind,
        elem_size,
        elem_stride,
        schema_version,
        persisted,
        direct_map_compatible,
    })
}

fn decode_chunk_directory(
    r: &mut Reader<'_>,
    chunk_len: usize,
) -> Result<Vec<ChunkDirEntry>, PersistError> {
    const DIR_ENTRY_BYTES: usize = 1 + 1 + 4 + 4 + 4;
    let len = r.read_u32()? as usize;
    if len > MAX_CHUNKS || len > r.remaining() / DIR_ENTRY_BYTES {
        return Err(PersistError::CorruptImage(
            "chunk directory exceeds MAX_CHUNKS or remaining bytes",
        ));
    }
    let mut dir = Vec::with_capacity(len);
    for _ in 0..len {
        let state = match r.read_u8()? {
            0 => ChunkState::Absent,
            1 => ChunkState::Present,
            3 => ChunkState::Retired,
            _ => return Err(PersistError::CorruptImage("invalid ChunkState in snapshot")),
        };
        let flags = r.read_u8()?;
        let dirty = (flags & 1) != 0;
        let gen_floor = r.read_u32()?;
        if (gen_floor & 1) != 0 || gen_floor > RETIRED_GEN {
            return Err(PersistError::CorruptImage(
                "invalid gen_floor in chunk directory",
            ));
        }
        let live_count = r.read_u32()?;
        let retired_count = r.read_u32()?;
        let counts_sum = (live_count as u64) + (retired_count as u64);
        if (live_count as usize) > chunk_len
            || (retired_count as usize) > chunk_len
            || counts_sum > chunk_len as u64
        {
            return Err(PersistError::CorruptImage(
                "chunk directory live_count/retired_count exceeds chunk_len",
            ));
        }
        match state {
            ChunkState::Absent if live_count != 0 || retired_count != 0 => {
                return Err(PersistError::CorruptImage(
                    "Absent chunk directory entry has non-zero live or retired counts",
                ));
            }
            ChunkState::Retired if live_count != 0 => {
                return Err(PersistError::CorruptImage(
                    "Retired chunk directory entry has non-zero live_count",
                ));
            }
            _ => {}
        }
        dir.push(ChunkDirEntry {
            state,
            gen_floor,
            live_count,
            retired_count,
            dirty,
        });
    }
    Ok(dir)
}

fn decode_chunk_free_state(
    r: &mut Reader<'_>,
    chunk_len: usize,
    chunk_directory: &[ChunkDirEntry],
) -> Result<Vec<ChunkFreeState>, PersistError> {
    let expected_words = chunk_len.div_ceil(64);
    let entry_bytes = expected_words
        .checked_mul(8)
        .and_then(|v| v.checked_add(20))
        .ok_or(PersistError::CorruptImage(
            "chunk_free_state entry size overflow",
        ))?;
    let count = r.read_u32()? as usize;
    if count > chunk_directory.len() || count > r.remaining() / entry_bytes {
        return Err(PersistError::CorruptImage(
            "chunk_free_state count exceeds directory length or remaining bytes",
        ));
    }
    let tail_bits = chunk_len % 64;
    let last_word_mask = if tail_bits == 0 {
        u64::MAX
    } else {
        (1u64 << tail_bits) - 1
    };

    let mut states = Vec::with_capacity(count);
    let mut prev_chunk_idx: Option<usize> = None;
    for _ in 0..count {
        let chunk_idx = r.read_u32()? as usize;
        if let Some(prev) = prev_chunk_idx
            && chunk_idx <= prev
        {
            return Err(PersistError::CorruptImage(
                "chunk_free_state entries are not strictly ascending",
            ));
        }
        prev_chunk_idx = Some(chunk_idx);
        let dir_entry = chunk_directory
            .get(chunk_idx)
            .ok_or(PersistError::CorruptImage(
                "chunk_free_state chunk_idx out of bounds",
            ))?;
        if dir_entry.state != ChunkState::Present {
            return Err(PersistError::CorruptImage(
                "chunk_free_state references non-Present chunk",
            ));
        }
        let live_count = r.read_u32()?;
        let retired_count = r.read_u32()?;
        let free_count = r.read_u32()?;
        if live_count != dir_entry.live_count || retired_count != dir_entry.retired_count {
            return Err(PersistError::CorruptImage(
                "chunk_free_state counts do not match ChunkDirectory",
            ));
        }
        let total = (live_count as u64) + (retired_count as u64) + (free_count as u64);
        if total != chunk_len as u64 {
            return Err(PersistError::CorruptImage(
                "chunk_free_state live + retired + free != chunk_len",
            ));
        }
        let word_count = r.read_u32()? as usize;
        if word_count != expected_words {
            return Err(PersistError::CorruptImage(
                "chunk_free_state bitmap word count mismatch",
            ));
        }
        let mut free_bitmap = Vec::with_capacity(word_count);
        let mut popcount = 0u64;
        for w_idx in 0..word_count {
            let word = r.read_u64()?;
            if w_idx + 1 == word_count && (word & !last_word_mask) != 0 {
                return Err(PersistError::CorruptImage(
                    "chunk_free_state bitmap has out-of-range bits set",
                ));
            }
            popcount += word.count_ones() as u64;
            free_bitmap.push(word);
        }
        if popcount != free_count as u64 {
            return Err(PersistError::CorruptImage(
                "chunk_free_state bitmap popcount does not match free_count",
            ));
        }
        states.push(ChunkFreeState {
            chunk_idx,
            live_count,
            retired_count,
            free_count,
            free_bitmap,
        });
    }
    let dir_present = chunk_directory
        .iter()
        .filter(|e| e.state == ChunkState::Present)
        .count();
    if states.len() != dir_present {
        return Err(PersistError::CorruptImage(
            "chunk_free_state count does not match Present chunks in ChunkDirectory",
        ));
    }
    Ok(states)
}

// ===========================================================================
// Deterministic integrity digest & alignment helpers
// ===========================================================================

#[inline]
pub(crate) fn checked_align_up(len: usize, align: usize) -> Option<usize> {
    if align == 0 || !align.is_power_of_two() {
        return None;
    }
    len.checked_add(align - 1).map(|v| v & !(align - 1))
}

#[inline]
pub(crate) fn align_up(len: usize, align: usize) -> usize {
    checked_align_up(len, align).expect("align_up overflow or non-power-of-two alignment")
}

fn fnv1a_64_image(bytes: &[u8]) -> u64 {
    wire::fnv1a_64_image(bytes)
}

fn finalize_image_digest(buf: &mut [u8]) -> u64 {
    wire::finalize_image_digest(buf)
}

fn verify_image_digest(bytes: &[u8]) -> Result<u64, PersistError> {
    if bytes.len() < SNAPSHOT_PREAMBLE_LEN {
        return Err(PersistError::CorruptImage("snapshot shorter than preamble"));
    }
    if bytes[..8] != SNAPSHOT_MAGIC {
        return Err(PersistError::InvalidMagic);
    }
    let stored = u64::from_le_bytes([
        bytes[DIGEST_FIELD_OFFSET],
        bytes[DIGEST_FIELD_OFFSET + 1],
        bytes[DIGEST_FIELD_OFFSET + 2],
        bytes[DIGEST_FIELD_OFFSET + 3],
        bytes[DIGEST_FIELD_OFFSET + 4],
        bytes[DIGEST_FIELD_OFFSET + 5],
        bytes[DIGEST_FIELD_OFFSET + 6],
        bytes[DIGEST_FIELD_OFFSET + 7],
    ]);
    let actual = fnv1a_64_image(bytes);
    if stored != actual {
        return Err(PersistError::ChecksumMismatch {
            expected: stored,
            actual,
        });
    }
    Ok(actual)
}

// ===========================================================================
// Shared RVTB0001 offline wire encoding helpers
// ===========================================================================

/// Shared low-level `RVTB0001` binary encoding helpers for offline table image
/// builders (such as template schema-upgrade rewriters in
/// `rvisor-warden-snapshot`).
///
/// All fallible encoders perform checked integer conversions and return
/// [`PersistError::CorruptImage`] on overflow rather than panicking.
pub mod wire {
    use super::{
        ChunkDirEntry, ChunkFreeState, ChunkState, ColumnDescriptor, PersistError, RETIRED_GEN,
        SNAPSHOT_MAGIC, SNAPSHOT_PAGE_SIZE, SNAPSHOT_PREAMBLE_LEN, SnapshotImageKind,
        TableSchemaDescriptor, checked_align_up,
    };

    /// Byte offset of the 8-byte little-endian `image_digest` field inside the
    /// `RVTB0001` preamble.
    pub const DIGEST_FIELD_OFFSET: usize = 20;

    /// Byte offset of the 4-byte little-endian `metadata_len` field inside the
    /// `RVTB0001` preamble.
    pub const METADATA_LEN_FIELD_OFFSET: usize = 36;

    /// Borrowed per-chunk payload buffers for [`encode_full_image`].
    #[derive(Clone, Debug)]
    pub struct OfflineChunk<'a> {
        /// Chunk index in the table's chunk directory.
        pub chunk_idx: usize,
        /// Page-aligned raw `Header` chunk bytes.
        pub header_bytes: &'a [u8],
        /// Page-aligned raw persisted-column chunk bytes, in schema column
        /// order.
        pub column_bytes: Vec<&'a [u8]>,
    }

    /// Encode the fixed 40-byte `RVTB0001` preamble with zeroed `image_digest`
    /// and `metadata_len` placeholders.
    pub fn write_preamble(
        out: &mut Vec<u8>,
        kind: SnapshotImageKind,
        page_size: u32,
        parent_digest: u64,
    ) {
        out.extend_from_slice(&SNAPSHOT_MAGIC);
        out.push(kind as u8);
        out.push(0u8); // flags
        out.extend_from_slice(&0u16.to_le_bytes()); // reserved
        out.extend_from_slice(&page_size.to_le_bytes());
        out.extend_from_slice(&(SNAPSHOT_PAGE_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&0u64.to_le_bytes()); // image_digest placeholder [20..28]
        out.extend_from_slice(&parent_digest.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // metadata_len placeholder [36..40]
        debug_assert_eq!(out.len(), SNAPSHOT_PREAMBLE_LEN);
    }

    /// Encode a [`TableSchemaDescriptor`] into `out`.
    pub fn encode_schema(
        out: &mut Vec<u8>,
        schema: &TableSchemaDescriptor,
    ) -> Result<(), PersistError> {
        out.extend_from_slice(&schema.kind_id.to_le_bytes());
        encode_str(out, &schema.kind_name)?;
        out.extend_from_slice(&schema.schema_version.to_le_bytes());
        out.extend_from_slice(&schema.chunk_shift.to_le_bytes());
        encode_column_descriptor(out, &schema.header)?;
        let col_count_u32 = u32::try_from(schema.columns.len())
            .map_err(|_| PersistError::CorruptImage("schema column count exceeds u32::MAX"))?;
        out.extend_from_slice(&col_count_u32.to_le_bytes());
        for col in &schema.columns {
            debug_assert!(col.persisted && !col.kind.is_lock());
            encode_column_descriptor(out, col)?;
        }
        Ok(())
    }

    /// Encode a single [`ColumnDescriptor`] into `out`.
    pub fn encode_column_descriptor(
        out: &mut Vec<u8>,
        col: &ColumnDescriptor,
    ) -> Result<(), PersistError> {
        out.extend_from_slice(&col.column_id.to_le_bytes());
        encode_str(out, &col.name)?;
        out.push(col.kind as u8);
        out.extend_from_slice(&col.elem_size.to_le_bytes());
        out.extend_from_slice(&col.elem_stride.to_le_bytes());
        out.extend_from_slice(&col.schema_version.to_le_bytes());
        out.push(u8::from(col.persisted));
        out.push(u8::from(col.direct_map_compatible));
        Ok(())
    }

    /// Encode a `u16`-length-prefixed UTF-8 string into `out`.
    pub fn encode_str(out: &mut Vec<u8>, s: &str) -> Result<(), PersistError> {
        let bytes = s.as_bytes();
        let len = u16::try_from(bytes.len())
            .map_err(|_| PersistError::CorruptImage("schema name exceeds u16::MAX bytes"))?;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(bytes);
        Ok(())
    }

    /// Encode a [`ChunkDirEntry`] slice into `out`.
    pub fn encode_chunk_directory(
        out: &mut Vec<u8>,
        dir: &[ChunkDirEntry],
    ) -> Result<(), PersistError> {
        let dir_len_u32 = u32::try_from(dir.len())
            .map_err(|_| PersistError::CorruptImage("chunk directory exceeds u32::MAX"))?;
        out.extend_from_slice(&dir_len_u32.to_le_bytes());
        for e in dir {
            let state = match e.state {
                ChunkState::Absent => 0u8,
                ChunkState::Present => 1u8,
                ChunkState::Retired => 3u8,
                ChunkState::Releasing => {
                    if e.gen_floor >= RETIRED_GEN {
                        3u8
                    } else {
                        0u8
                    }
                }
            };
            out.push(state);
            out.push(u8::from(e.dirty));
            out.extend_from_slice(&e.gen_floor.to_le_bytes());
            out.extend_from_slice(&e.live_count.to_le_bytes());
            out.extend_from_slice(&e.retired_count.to_le_bytes());
        }
        Ok(())
    }

    /// Encode a [`ChunkFreeState`] slice into `out`.
    pub fn encode_chunk_free_state(
        out: &mut Vec<u8>,
        free_states: &[ChunkFreeState],
    ) -> Result<(), PersistError> {
        let fs_len_u32 = u32::try_from(free_states.len())
            .map_err(|_| PersistError::CorruptImage("chunk free state count exceeds u32::MAX"))?;
        out.extend_from_slice(&fs_len_u32.to_le_bytes());
        for fs in free_states {
            let chunk_idx_u32 = u32::try_from(fs.chunk_idx).map_err(|_| {
                PersistError::CorruptImage("chunk_free_state chunk_idx exceeds u32::MAX")
            })?;
            let bitmap_len_u32 = u32::try_from(fs.free_bitmap.len())
                .map_err(|_| PersistError::CorruptImage("free_bitmap exceeds u32::MAX"))?;
            out.extend_from_slice(&chunk_idx_u32.to_le_bytes());
            out.extend_from_slice(&fs.live_count.to_le_bytes());
            out.extend_from_slice(&fs.retired_count.to_le_bytes());
            out.extend_from_slice(&fs.free_count.to_le_bytes());
            out.extend_from_slice(&bitmap_len_u32.to_le_bytes());
            for &word in &fs.free_bitmap {
                out.extend_from_slice(&word.to_le_bytes());
            }
        }
        Ok(())
    }

    /// Round `len` up to the next multiple of power-of-two `align`.
    #[inline]
    pub fn align_up(len: usize, align: usize) -> Result<usize, PersistError> {
        if align == 0 || !align.is_power_of_two() {
            return Err(PersistError::CorruptImage("invalid alignment"));
        }
        checked_align_up(len, align).ok_or(PersistError::CorruptImage("align_up overflow"))
    }

    /// Compute the deterministic non-zero 64-bit FNV-1a integrity digest of an
    /// `RVTB0001` image, treating the 8-byte digest field at
    /// [`DIGEST_FIELD_OFFSET`] as zeros.
    ///
    /// # Panics
    /// Panics if `bytes.len() < SNAPSHOT_PREAMBLE_LEN`.
    pub fn fnv1a_64_image(bytes: &[u8]) -> u64 {
        const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
        const PRIME: u64 = 0x0000_0100_0000_01b3;
        let mut h = OFFSET_BASIS;
        let digest_end = DIGEST_FIELD_OFFSET + 8;
        for &b in &bytes[..DIGEST_FIELD_OFFSET] {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
        for _ in 0..8 {
            h = h.wrapping_mul(PRIME);
        }
        for &b in &bytes[digest_end..] {
            h ^= b as u64;
            h = h.wrapping_mul(PRIME);
        }
        if h == 0 { 1 } else { h }
    }

    /// Compute and write the `RVTB0001` integrity digest into `buf`'s preamble,
    /// returning the finalized digest.
    ///
    /// # Panics
    /// Panics if `buf.len() < SNAPSHOT_PREAMBLE_LEN`.
    pub fn finalize_image_digest(buf: &mut [u8]) -> u64 {
        assert!(buf.len() >= SNAPSHOT_PREAMBLE_LEN);
        let digest = fnv1a_64_image(buf);
        buf[DIGEST_FIELD_OFFSET..DIGEST_FIELD_OFFSET + 8].copy_from_slice(&digest.to_le_bytes());
        digest
    }

    /// Assemble a complete, page-aligned, digest-finalized `RVTB0001` full
    /// table image from offline materialized chunk buffers.
    pub fn encode_full_image(
        page_size: u32,
        schema: &TableSchemaDescriptor,
        initial_generation: u32,
        retired_total: u64,
        chunk_directory: &[ChunkDirEntry],
        chunk_free_state: &[ChunkFreeState],
        chunks: &[OfflineChunk<'_>],
    ) -> Result<Vec<u8>, PersistError> {
        let ps = page_size as usize;
        if ps < SNAPSHOT_PAGE_SIZE || !ps.is_power_of_two() {
            return Err(PersistError::CorruptImage("invalid RVTB page_size"));
        }

        let mut out = Vec::new();
        write_preamble(&mut out, SnapshotImageKind::Full, page_size, 0);
        encode_schema(&mut out, schema)?;
        out.extend_from_slice(&initial_generation.to_le_bytes());
        out.extend_from_slice(&retired_total.to_le_bytes());
        encode_chunk_directory(&mut out, chunk_directory)?;
        encode_chunk_free_state(&mut out, chunk_free_state)?;

        let col_count = schema.columns.len();
        let per_chunk_placement = col_count
            .checked_mul(12)
            .and_then(|v| v.checked_add(16))
            .ok_or(PersistError::CorruptImage("placement table row overflow"))?;
        let placement_table_len = chunks
            .len()
            .checked_mul(per_chunk_placement)
            .and_then(|v| v.checked_add(4))
            .ok_or(PersistError::CorruptImage(
                "placement table length overflow",
            ))?;
        let metadata_end = out
            .len()
            .checked_add(placement_table_len)
            .ok_or(PersistError::CorruptImage("RVTB metadata length overflow"))?;
        let data_start = align_up(metadata_end, ps)?;

        let chunks_len_u32 = u32::try_from(chunks.len())
            .map_err(|_| PersistError::CorruptImage("chunk count exceeds u32::MAX"))?;
        out.extend_from_slice(&chunks_len_u32.to_le_bytes());
        let mut cursor = u64::try_from(data_start)
            .map_err(|_| PersistError::CorruptImage("RVTB data_start exceeds u64::MAX"))?;
        for chunk in chunks {
            if chunk.column_bytes.len() != col_count {
                return Err(PersistError::CorruptImage(
                    "offline chunk column count does not match schema",
                ));
            }
            let chunk_idx_u32 = u32::try_from(chunk.chunk_idx)
                .map_err(|_| PersistError::CorruptImage("chunk_idx exceeds u32::MAX"))?;
            let hdr_len_u32 = u32::try_from(chunk.header_bytes.len())
                .map_err(|_| PersistError::CorruptImage("header chunk exceeds u32::MAX"))?;
            out.extend_from_slice(&chunk_idx_u32.to_le_bytes());
            out.extend_from_slice(&cursor.to_le_bytes());
            out.extend_from_slice(&hdr_len_u32.to_le_bytes());
            cursor = cursor
                .checked_add(chunk.header_bytes.len() as u64)
                .ok_or(PersistError::CorruptImage("RVTB image offset overflow"))?;
            for col_buf in &chunk.column_bytes {
                let col_len_u32 = u32::try_from(col_buf.len())
                    .map_err(|_| PersistError::CorruptImage("column chunk exceeds u32::MAX"))?;
                out.extend_from_slice(&cursor.to_le_bytes());
                out.extend_from_slice(&col_len_u32.to_le_bytes());
                cursor = cursor
                    .checked_add(col_buf.len() as u64)
                    .ok_or(PersistError::CorruptImage("RVTB image offset overflow"))?;
            }
        }
        debug_assert_eq!(out.len(), metadata_end);

        let meta_len_u32 = u32::try_from(metadata_end)
            .map_err(|_| PersistError::CorruptImage("RVTB metadata exceeds u32::MAX"))?;
        out[METADATA_LEN_FIELD_OFFSET..METADATA_LEN_FIELD_OFFSET + 4]
            .copy_from_slice(&meta_len_u32.to_le_bytes());

        out.resize(data_start, 0);
        for chunk in chunks {
            out.extend_from_slice(chunk.header_bytes);
            for col_buf in &chunk.column_bytes {
                out.extend_from_slice(col_buf);
            }
        }

        let _ = finalize_image_digest(&mut out);
        Ok(out)
    }
}

/// Returns `true` if every byte in `slice` is `0`.
#[inline]
pub(crate) fn is_all_zero(slice: &[u8]) -> bool {
    slice.iter().all(|&b| b == 0)
}
