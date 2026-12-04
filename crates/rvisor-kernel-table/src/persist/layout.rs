//! Snapshot inspection, image kind/mode tags, and base-layout metadata parsing.

use crate::table::{ChunkDirEntry, ChunkState};

use super::decode::{Reader, decode_snapshot_info, verify_image_digest};
use super::encode::checked_align_up;
use super::{ChunkFreeState, PersistError, SNAPSHOT_PREAMBLE_LEN, TableSchemaDescriptor};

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
    pub(super) fn from_u8(v: u8) -> Result<Self, PersistError> {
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
    pub(super) fn from_u8(v: u8) -> Result<Self, PersistError> {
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
