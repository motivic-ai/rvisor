//! Binary decoding helpers, delta parsing, and integrity digest verification.

use std::collections::HashSet;

use crate::storage::MAX_CHUNKS;
use crate::table::{ChunkDirEntry, ChunkState, RETIRED_GEN};

use super::wire;
use super::{
    ChunkFreeState, ColumnDescriptor, ColumnKind, DeltaChunkMode, PersistError, SNAPSHOT_MAGIC,
    SNAPSHOT_PAGE_SIZE, SNAPSHOT_PREAMBLE_LEN, SnapshotImageKind, TableSchemaDescriptor,
    TableSnapshotInfo,
};

const DIGEST_FIELD_OFFSET: usize = wire::DIGEST_FIELD_OFFSET;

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
// Binary decoding helpers
// ===========================================================================

pub(super) struct Reader<'a> {
    buf: &'a [u8],
    pub(super) pos: usize,
}

impl<'a> Reader<'a> {
    pub(super) fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    pub(super) fn remaining(&self) -> usize {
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

    pub(super) fn read_u32(&mut self) -> Result<u32, PersistError> {
        let b = self.read_slice(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    pub(super) fn read_u64(&mut self) -> Result<u64, PersistError> {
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

pub(super) fn decode_snapshot_info(r: &mut Reader<'_>) -> Result<TableSnapshotInfo, PersistError> {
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

pub(super) fn verify_image_digest(bytes: &[u8]) -> Result<u64, PersistError> {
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
    let actual = wire::fnv1a_64_image(bytes);
    if stored != actual {
        return Err(PersistError::ChecksumMismatch {
            expected: stored,
            actual,
        });
    }
    Ok(actual)
}
