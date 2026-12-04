//! Binary encoding helpers (Full & DirtyDelta) and alignment utilities.

use crate::table::ChunkDirEntry;

use super::wire;
use super::{
    ChunkFreeState, DeltaChunkMode, DirtyPageSlice, SNAPSHOT_PAGE_SIZE, SnapshotImageKind,
    TableSchemaDescriptor,
};

const METADATA_LEN_FIELD_OFFSET: usize = wire::METADATA_LEN_FIELD_OFFSET;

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

pub(super) fn encode_chunk_directory(out: &mut Vec<u8>, dir: &[ChunkDirEntry]) {
    wire::encode_chunk_directory(out, dir)
        .expect("in-memory chunk directory exceeds RVTB0001 wire limits");
}

pub(super) fn encode_chunk_free_state(out: &mut Vec<u8>, free_states: &[ChunkFreeState]) {
    wire::encode_chunk_free_state(out, free_states)
        .expect("in-memory chunk free state exceeds RVTB0001 wire limits");
}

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

fn finalize_image_digest(buf: &mut [u8]) -> u64 {
    wire::finalize_image_digest(buf)
}

/// Returns `true` if every byte in `slice` is `0`.
#[inline]
pub(crate) fn is_all_zero(slice: &[u8]) -> bool {
    slice.iter().all(|&b| b == 0)
}
