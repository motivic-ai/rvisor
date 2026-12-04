//! Dirty-page query types, free-slot snapshot state, and `Host::dirty_pages`
//! query helper (Rule H1).

use rvisor_kernel_core::{HostError, HostRegion, host};

use crate::table::ChunkDirEntry;

use super::encode::{encode_chunk_directory, encode_chunk_free_state};
use super::{ColumnDescriptor, PersistError, SNAPSHOT_PAGE_SIZE, TableSchemaDescriptor};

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
