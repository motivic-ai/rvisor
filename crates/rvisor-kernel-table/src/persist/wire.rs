//! Shared low-level `RVTB0001` binary encoding helpers for offline table image
//! builders (such as template schema-upgrade rewriters in
//! `rvisor-warden-snapshot`).
//!
//! All fallible encoders perform checked integer conversions and return
//! [`PersistError::CorruptImage`] on overflow rather than panicking.

use crate::table::{ChunkDirEntry, ChunkState, RETIRED_GEN};

use super::{
    ChunkFreeState, ColumnDescriptor, PersistError, SNAPSHOT_MAGIC, SNAPSHOT_PAGE_SIZE,
    SNAPSHOT_PREAMBLE_LEN, SnapshotImageKind, TableSchemaDescriptor, checked_align_up,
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
