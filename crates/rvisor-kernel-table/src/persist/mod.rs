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
//!   [`TableSchemaDescriptor`], [`ChunkDirEntry`](crate::ChunkDirEntry) directory,
//!   per-chunk free-slot bitmaps, and page-aligned chunk offset table), followed
//!   by page-aligned raw chunk regions (`Header` + every persisted column; never
//!   `LockColumn`s). Because every chunk payload starts at a `page_size`-aligned
//!   offset with exact in-memory element stride, `restore_mapped_base` can map
//!   clean chunks directly via `Host::map_readonly_private` with zero copies and
//!   zero private pages.
//! - **Incremental dirty delta (`SnapshotImageKind::DirtyDelta`)**: carries the
//!   updated [`ChunkDirEntry`](crate::ChunkDirEntry) directory and free-slot
//!   summary plus ONLY the dirty 4 KiB pages reported by `Host::dirty_pages`
//!   (and `ReplaceZeroed` chunks for newly allocated or released-and-reallocated
//!   chunks so stale base bytes can never leak across `MADV_DONTNEED` / chunk
//!   reuse).

use core::fmt;

use rvisor_kernel_core::HostError;

mod decode;
mod dirty;
mod encode;
mod layout;
mod schema;
mod upgrade;
pub mod wire;

pub(crate) use decode::{
    ParsedChunkDelta, ParsedColDelta, ParsedDelta, ParsedPageRef, parse_delta,
};
pub(crate) use dirty::query_region_dirty_pages;
pub use dirty::{ChunkFreeState, ColumnDirtyPages, DirtyPageSlice, TableDirtySnapshot};
pub(crate) use encode::{
    DeltaChunkInput, FullChunkInput, align_up, checked_align_up, encode_delta_image,
    encode_full_image, is_all_zero,
};
pub use layout::{
    BaseChunkPlacement, DeltaChunkMode, SnapshotImageKind, TableBaseLayout, TableSnapshotInfo,
    inspect_snapshot, parse_base_layout, parse_base_layout_header_only,
};
pub use schema::{ColumnDescriptor, ColumnKind, ColumnSpec, TableSchemaDescriptor};
pub(crate) use upgrade::SourceChunkCol;
pub use upgrade::{AdditiveZeroUpgrade, ColumnUpgradePlan, SourceRowView, TableSchemaUpgrade};

/// Magic header identifying an rvisor columnar table snapshot image (`RVTB0001`).
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"RVTB0001";

/// Dirty-page granularity in bytes (`4 KiB`), matching [`rvisor_kernel_core::Host::dirty_pages`].
pub const SNAPSHOT_PAGE_SIZE: usize = 4096;

/// Fixed byte length of the binary image preamble before the variable-length
/// schema section.
pub const SNAPSHOT_PREAMBLE_LEN: usize = 40;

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
