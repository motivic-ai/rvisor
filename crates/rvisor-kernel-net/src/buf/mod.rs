//! 4 KiB Copy-on-Write extent-backed socket ring buffers and 4 KiB-page-aligned
//! plain-data columnar storage with per-page dirty bitmaps.
//!
//! Designed so that:
//! - Idle connections consume **0 bytes** of socket-buffer memory regardless of
//!   advertised `SO_RCVBUF` / `SO_SNDBUF` capacity (256 KiB – 4 MiB).
//! - Stop-the-world snapshots clone only extent handles (`O(occupied_extents)`
//!   refcount bumps, zero payload byte copies) and copy only dirty 4 KiB column pages.
//! - Bulk TX paths read directly out of extent slices via scatter-gather
//!   (`peek_at_into` / `for_each_slice`) with zero intermediate scratch `Vec` copies.

use std::collections::VecDeque;
use std::sync::Arc;

use crate::abi::SnapshotError;

/// Fixed extent and column page granularity in rvisor (4 KiB).
pub const EXTENT_SIZE: usize = 4096;

/// Alias for 4 KiB column page size.
pub const PAGE_SIZE: usize = EXTENT_SIZE;

/// Maximum unshared extents retained per shard free-list to preserve L1/L2 locality
/// without hoarding memory across idle periods.
pub const DEFAULT_SHARD_FREE_LIST_CAP: usize = 64;

/// Abstraction over a 4 KiB Copy-on-Write extent page.
///
/// The default [`CowExtentPage`] uses `Arc<[u8; 4096]>` so pure-Rust packet tests
/// and standalone sandboxes require no global `Host` singleton, while future warden
/// integrations can plug in a `rvisor-kernel-frames`-backed implementation.
pub trait ExtentBacking: Clone {
    fn new_zeroed() -> Self;
    fn as_slice(&self) -> &[u8; EXTENT_SIZE];
    fn make_mut(&mut self) -> (&mut [u8; EXTENT_SIZE], bool);
    fn is_shared(&self) -> bool;
}

/// Pure-Rust reference-counted 4 KiB CoW extent page (`#![forbid(unsafe_code)]`).
#[derive(Clone, Debug)]
pub struct CowExtentPage(Arc<[u8; EXTENT_SIZE]>);

impl CowExtentPage {
    #[inline]
    pub fn new_zeroed() -> Self {
        Self(Arc::new([0u8; EXTENT_SIZE]))
    }

    #[inline]
    pub fn from_array(data: [u8; EXTENT_SIZE]) -> Self {
        Self(Arc::new(data))
    }

    #[inline]
    pub fn as_slice(&self) -> &[u8; EXTENT_SIZE] {
        &self.0
    }

    /// Returns a mutable reference to the 4 KiB page. If shared (`strong_count > 1`),
    /// performs copy-on-write and returns `true` for the `cow_copied` flag.
    #[inline]
    pub fn make_mut(&mut self) -> (&mut [u8; EXTENT_SIZE], bool) {
        let was_shared = Arc::strong_count(&self.0) > 1;
        let inner = Arc::make_mut(&mut self.0);
        (inner, was_shared)
    }

    #[inline]
    pub fn is_shared(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    #[inline]
    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }
}

impl ExtentBacking for CowExtentPage {
    #[inline]
    fn new_zeroed() -> Self {
        Self::new_zeroed()
    }

    #[inline]
    fn as_slice(&self) -> &[u8; EXTENT_SIZE] {
        self.as_slice()
    }

    #[inline]
    fn make_mut(&mut self) -> (&mut [u8; EXTENT_SIZE], bool) {
        self.make_mut()
    }

    #[inline]
    fn is_shared(&self) -> bool {
        self.is_shared()
    }
}

/// Per-shard reusable pool of unshared 4 KiB extent pages.
///
/// Recycling pages within a single shard keeps steady-state bulk TCP flows hot in
/// L1/L2 cache and eliminates global allocator contention across cores.
#[derive(Clone, Debug)]
pub struct ExtentFreeList {
    pages: Vec<CowExtentPage>,
    max_pages: usize,
}

impl Default for ExtentFreeList {
    fn default() -> Self {
        Self::with_limit(DEFAULT_SHARD_FREE_LIST_CAP)
    }
}

impl ExtentFreeList {
    pub fn with_limit(max_pages: usize) -> Self {
        Self {
            pages: Vec::with_capacity(max_pages.min(64)),
            max_pages,
        }
    }

    #[inline]
    pub fn alloc(&mut self) -> CowExtentPage {
        while let Some(page) = self.pages.pop() {
            if !page.is_shared() {
                return page;
            }
        }
        CowExtentPage::new_zeroed()
    }

    #[inline]
    pub fn recycle(&mut self, page: CowExtentPage) {
        if !page.is_shared() && self.pages.len() < self.max_pages {
            self.pages.push(page);
        }
    }

    #[inline]
    pub fn cached_pages(&self) -> usize {
        self.pages.len()
    }

    pub fn clear(&mut self) {
        self.pages.clear();
    }
}

/// Zero-copy CoW snapshot of an [`ExtentRingBuf`].
///
/// Captures only extent references (`Arc` refcount bumps) without copying 4 KiB payloads.
#[derive(Clone, Debug)]
pub struct ExtentRingSnapshot {
    pub capacity: usize,
    pub head_offset: usize,
    pub len: usize,
    pub extents: Vec<CowExtentPage>,
}

impl ExtentRingSnapshot {
    /// Materialize the logical buffered bytes for durable binary serialization.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.len);
        let mut rem = self.len;
        let mut abs = self.head_offset;
        while rem > 0 {
            let ext_idx = abs / EXTENT_SIZE;
            let ext_off = abs % EXTENT_SIZE;
            let chunk = (EXTENT_SIZE - ext_off).min(rem);
            out.extend_from_slice(&self.extents[ext_idx].as_slice()[ext_off..ext_off + chunk]);
            abs += chunk;
            rem -= chunk;
        }
        out
    }

    /// Reconstruct a snapshot from durable serialized bytes.
    pub fn from_bytes(capacity: usize, data: &[u8]) -> Self {
        let mut pool = ExtentFreeList::with_limit(0);
        let mut ring = ExtentRingBuf::new(capacity.max(data.len()));
        ring.write(data, &mut pool);
        ring.snapshot_cow()
    }
}

/// 4 KiB CoW extent-backed circular socket buffer with lazy extent allocation,
/// zero-copy CoW snapshots, and direct scatter-gather reads for zero-scratch TX.
#[derive(Clone, Debug)]
pub struct ExtentRingBuf {
    capacity: usize,
    /// Byte offset inside `extents[0]` where readable data begins (`0..EXTENT_SIZE`).
    head_offset: usize,
    /// Total readable bytes currently buffered.
    len: usize,
    /// Ordered ring of resident 4 KiB extents holding `[head_offset .. head_offset + len)`.
    extents: VecDeque<CowExtentPage>,
    /// Total CoW page copies triggered on write after snapshot/fork.
    cow_copies: u64,
}

impl ExtentRingBuf {
    #[inline]
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            head_offset: 0,
            len: 0,
            extents: VecDeque::new(),
            cow_copies: 0,
        }
    }

    #[inline]
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    #[inline]
    pub fn set_capacity(&mut self, new_capacity: usize) {
        self.capacity = new_capacity;
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub fn available(&self) -> usize {
        self.capacity.saturating_sub(self.len)
    }

    #[inline]
    pub fn resident_extents(&self) -> usize {
        self.extents.len()
    }

    #[inline]
    pub fn resident_bytes(&self) -> usize {
        self.extents.len() * EXTENT_SIZE
    }

    #[inline]
    pub fn cow_copies(&self) -> u64 {
        self.cow_copies
    }

    /// Append bytes to the tail of the extent ring, returning how many bytes were written.
    pub fn write(&mut self, data: &[u8], pool: &mut ExtentFreeList) -> usize {
        let to_write = data.len().min(self.available());
        if to_write == 0 {
            return 0;
        }
        let mut src_pos = 0usize;
        while src_pos < to_write {
            let tail_abs = self.head_offset + self.len;
            let ext_idx = tail_abs / EXTENT_SIZE;
            let ext_off = tail_abs % EXTENT_SIZE;
            if ext_idx >= self.extents.len() {
                self.extents.push_back(pool.alloc());
            }
            let room = EXTENT_SIZE - ext_off;
            let chunk = (to_write - src_pos).min(room);
            let (buf, copied) = self.extents[ext_idx].make_mut();
            if copied {
                self.cow_copies += 1;
            }
            buf[ext_off..ext_off + chunk].copy_from_slice(&data[src_pos..src_pos + chunk]);
            self.len += chunk;
            src_pos += chunk;
        }
        to_write
    }

    /// Append bytes bypassing the configured soft capacity (used when accepting already-windowed
    /// segments after a buffer shrink so advertised window is never broken).
    pub fn write_unchecked_cap(&mut self, data: &[u8], pool: &mut ExtentFreeList) -> usize {
        if data.is_empty() {
            return 0;
        }
        let mut src_pos = 0usize;
        while src_pos < data.len() {
            let tail_abs = self.head_offset + self.len;
            let ext_idx = tail_abs / EXTENT_SIZE;
            let ext_off = tail_abs % EXTENT_SIZE;
            if ext_idx >= self.extents.len() {
                self.extents.push_back(pool.alloc());
            }
            let room = EXTENT_SIZE - ext_off;
            let chunk = (data.len() - src_pos).min(room);
            let (buf, copied) = self.extents[ext_idx].make_mut();
            if copied {
                self.cow_copies += 1;
            }
            buf[ext_off..ext_off + chunk].copy_from_slice(&data[src_pos..src_pos + chunk]);
            self.len += chunk;
            src_pos += chunk;
        }
        data.len()
    }

    /// Read bytes from the front into `dst`, releasing fully consumed extents back to `pool`.
    pub fn read(&mut self, dst: &mut [u8], pool: &mut ExtentFreeList) -> usize {
        let to_read = dst.len().min(self.len);
        if to_read == 0 {
            return 0;
        }
        let mut dst_pos = 0usize;
        while dst_pos < to_read {
            let page = &self.extents[0];
            let avail = (EXTENT_SIZE - self.head_offset).min(to_read - dst_pos);
            dst[dst_pos..dst_pos + avail]
                .copy_from_slice(&page.as_slice()[self.head_offset..self.head_offset + avail]);
            self.head_offset += avail;
            self.len -= avail;
            dst_pos += avail;
            if self.head_offset == EXTENT_SIZE || self.len == 0 {
                if let Some(old) = self.extents.pop_front() {
                    pool.recycle(old);
                }
                self.head_offset = 0;
            }
        }
        to_read
    }

    /// Copy up to `dst.len()` bytes starting at `offset` from head directly into `dst`
    /// without mutating the ring buffer and without any intermediate allocation.
    #[inline]
    pub fn peek_at_into(&self, offset: usize, dst: &mut [u8]) -> usize {
        if offset >= self.len || dst.is_empty() {
            return 0;
        }
        let avail = (self.len - offset).min(dst.len());
        let mut rem = avail;
        let mut dst_pos = 0usize;
        let mut abs = self.head_offset + offset;
        while rem > 0 {
            let ext_idx = abs / EXTENT_SIZE;
            let ext_off = abs % EXTENT_SIZE;
            let chunk = (EXTENT_SIZE - ext_off).min(rem);
            dst[dst_pos..dst_pos + chunk]
                .copy_from_slice(&self.extents[ext_idx].as_slice()[ext_off..ext_off + chunk]);
            abs += chunk;
            dst_pos += chunk;
            rem -= chunk;
        }
        avail
    }

    /// Zero-copy scatter-gather visitor over contiguous slices covering `[offset .. offset + n)`.
    ///
    /// Returns the total byte count visited (`min(max_len, len.saturating_sub(offset))`).
    #[inline]
    pub fn for_each_slice<F>(&self, offset: usize, max_len: usize, mut f: F) -> usize
    where
        F: FnMut(&[u8]),
    {
        if offset >= self.len || max_len == 0 {
            return 0;
        }
        let avail = (self.len - offset).min(max_len);
        let mut rem = avail;
        let mut abs = self.head_offset + offset;
        while rem > 0 {
            let ext_idx = abs / EXTENT_SIZE;
            let ext_off = abs % EXTENT_SIZE;
            let chunk = (EXTENT_SIZE - ext_off).min(rem);
            f(&self.extents[ext_idx].as_slice()[ext_off..ext_off + chunk]);
            abs += chunk;
            rem -= chunk;
        }
        avail
    }

    /// Consume `count` bytes from the front of the buffer (e.g., when TCP `snd_una` advances).
    pub fn consume(&mut self, count: usize, pool: &mut ExtentFreeList) -> usize {
        let mut rem = count.min(self.len);
        let consumed = rem;
        while rem > 0 {
            let step = (EXTENT_SIZE - self.head_offset).min(rem);
            self.head_offset += step;
            self.len -= step;
            rem -= step;
            if self.head_offset == EXTENT_SIZE || self.len == 0 {
                if let Some(old) = self.extents.pop_front() {
                    pool.recycle(old);
                }
                self.head_offset = 0;
            }
        }
        consumed
    }

    /// Discard all buffered bytes and recycle all unshared extents.
    pub fn clear(&mut self, pool: &mut ExtentFreeList) {
        while let Some(old) = self.extents.pop_front() {
            pool.recycle(old);
        }
        self.head_offset = 0;
        self.len = 0;
    }

    /// Zero-copy CoW snapshot: clones only extent handles, never copying 4 KiB bytes.
    pub fn snapshot_cow(&self) -> ExtentRingSnapshot {
        ExtentRingSnapshot {
            capacity: self.capacity,
            head_offset: self.head_offset,
            len: self.len,
            extents: self.extents.iter().cloned().collect(),
        }
    }

    /// Restore an [`ExtentRingBuf`] sharing the CoW extent pages of `snap`.
    pub fn restore_cow(snap: &ExtentRingSnapshot) -> Self {
        Self {
            capacity: snap.capacity,
            head_offset: snap.head_offset,
            len: snap.len,
            extents: snap.extents.iter().cloned().collect(),
            cow_copies: 0,
        }
    }
}

/// Captured dirty-page delta for one fixed-width column during a stop-the-world snapshot pause.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DirtyColumnPages {
    pub live_rows: usize,
    pub total_pages: usize,
    pub page_indices: Vec<u32>,
    pub data: Vec<u8>,
}

/// 4 KiB-page-backed plain-data column store with per-page dirty bitmaps.
///
/// `ROW_SIZE` must be a power of two `<= 4096` so no row ever straddles a 4 KiB page.
#[derive(Clone, Debug)]
pub struct ColumnStore<const ROW_SIZE: usize> {
    bytes: Vec<u8>,
    dirty_bitmap: Vec<u64>,
    row_capacity: usize,
    live_rows: usize,
}

impl<const ROW_SIZE: usize> ColumnStore<ROW_SIZE> {
    pub const ROWS_PER_PAGE: usize = PAGE_SIZE / ROW_SIZE;

    pub fn with_capacity(rows: usize) -> Self {
        assert!(
            ROW_SIZE.is_power_of_two() && ROW_SIZE <= PAGE_SIZE,
            "ROW_SIZE must be a power of two <= 4096"
        );
        let pages = rows.div_ceil(Self::ROWS_PER_PAGE).max(1);
        let words = pages.div_ceil(64);
        Self {
            bytes: vec![0u8; pages * PAGE_SIZE],
            dirty_bitmap: vec![0u64; words],
            row_capacity: pages * Self::ROWS_PER_PAGE,
            live_rows: 0,
        }
    }

    /// O(1) additive zero-default column allocation for M8 schema upgrades.
    ///
    /// Allocates zeroed backing pages for `live_rows` without rewriting any existing column.
    pub fn new_zeroed_for_rows(live_rows: usize) -> Self {
        let mut store = Self::with_capacity(live_rows);
        store.live_rows = live_rows;
        store
    }

    pub fn ensure_row(&mut self, index: usize) {
        if index >= self.row_capacity {
            let needed_pages = (index + 1).div_ceil(Self::ROWS_PER_PAGE);
            let current_pages = self.bytes.len() / PAGE_SIZE;
            let new_pages = needed_pages.max(current_pages * 2);
            self.bytes.resize(new_pages * PAGE_SIZE, 0);
            let new_words = new_pages.div_ceil(64);
            if new_words > self.dirty_bitmap.len() {
                self.dirty_bitmap.resize(new_words, 0);
            }
            self.row_capacity = new_pages * Self::ROWS_PER_PAGE;
        }
        if index + 1 > self.live_rows {
            self.live_rows = index + 1;
        }
    }

    #[inline]
    pub fn live_rows(&self) -> usize {
        self.live_rows
    }

    #[inline]
    pub fn row_bytes(&self, index: usize) -> &[u8] {
        let off = index * ROW_SIZE;
        &self.bytes[off..off + ROW_SIZE]
    }

    #[inline]
    pub fn row_bytes_mut(&mut self, index: usize) -> &mut [u8] {
        let off = index * ROW_SIZE;
        let page = off / PAGE_SIZE;
        self.dirty_bitmap[page / 64] |= 1u64 << (page % 64);
        &mut self.bytes[off..off + ROW_SIZE]
    }

    #[inline]
    pub fn total_pages(&self) -> usize {
        self.live_rows.div_ceil(Self::ROWS_PER_PAGE)
    }

    pub fn dirty_page_count(&self) -> usize {
        self.dirty_bitmap
            .iter()
            .map(|w| w.count_ones() as usize)
            .sum()
    }

    pub fn clear_dirty_bits(&mut self) {
        self.dirty_bitmap.fill(0);
    }

    pub fn mark_all_dirty(&mut self) {
        let pages = self.total_pages();
        for p in 0..pages {
            self.dirty_bitmap[p / 64] |= 1u64 << (p % 64);
        }
    }

    /// Copy ONLY dirty 4 KiB pages into `out` and clear dirty bits (incremental snapshot pass).
    pub fn snapshot_dirty_pages(&mut self, out: &mut DirtyColumnPages) -> usize {
        out.live_rows = self.live_rows;
        out.total_pages = self.total_pages();
        out.page_indices.clear();
        out.data.clear();
        let dirty_count = self.dirty_page_count();
        if dirty_count == 0 {
            return 0;
        }
        out.page_indices.reserve(dirty_count);
        out.data.reserve(dirty_count * PAGE_SIZE);
        for (word_idx, word) in self.dirty_bitmap.iter_mut().enumerate() {
            let mut bits = *word;
            if bits == 0 {
                continue;
            }
            *word = 0;
            while bits != 0 {
                let tz = bits.trailing_zeros() as usize;
                let page = word_idx * 64 + tz;
                let off = page * PAGE_SIZE;
                if off + PAGE_SIZE <= self.bytes.len() {
                    out.page_indices.push(page as u32);
                    out.data
                        .extend_from_slice(&self.bytes[off..off + PAGE_SIZE]);
                }
                bits &= bits - 1;
            }
        }
        out.page_indices.len()
    }

    /// Snapshot ALL live 4 KiB pages (full base snapshot or durable checkpoint).
    pub fn snapshot_all_pages(&self) -> DirtyColumnPages {
        let pages = self.total_pages();
        let mut page_indices = Vec::with_capacity(pages);
        for p in 0..pages {
            page_indices.push(p as u32);
        }
        let data = self.bytes[..pages * PAGE_SIZE].to_vec();
        DirtyColumnPages {
            live_rows: self.live_rows,
            total_pages: pages,
            page_indices,
            data,
        }
    }

    /// Apply a dirty-page delta (or full page dump) onto this column store.
    pub fn apply_dirty_pages(&mut self, delta: &DirtyColumnPages) -> Result<(), SnapshotError> {
        if delta.data.len() != delta.page_indices.len() * PAGE_SIZE {
            return Err(SnapshotError::InvalidData(
                "dirty column page byte length mismatch",
            ));
        }
        let max_page = delta
            .page_indices
            .iter()
            .copied()
            .max()
            .map(|p| p as usize + 1)
            .unwrap_or(0)
            .max(delta.total_pages)
            .max(1);
        let current_pages = self.bytes.len() / PAGE_SIZE;
        if max_page > current_pages {
            self.bytes.resize(max_page * PAGE_SIZE, 0);
            let new_words = max_page.div_ceil(64);
            if new_words > self.dirty_bitmap.len() {
                self.dirty_bitmap.resize(new_words, 0);
            }
            self.row_capacity = max_page * Self::ROWS_PER_PAGE;
        }
        for (i, &page_idx) in delta.page_indices.iter().enumerate() {
            let dst_off = (page_idx as usize) * PAGE_SIZE;
            let src_off = i * PAGE_SIZE;
            self.bytes[dst_off..dst_off + PAGE_SIZE]
                .copy_from_slice(&delta.data[src_off..src_off + PAGE_SIZE]);
        }
        self.live_rows = self.live_rows.max(delta.live_rows);
        Ok(())
    }

    /// Reconstruct a fresh column store from a full page snapshot.
    pub fn restore_from_pages(delta: &DirtyColumnPages) -> Result<Self, SnapshotError> {
        let mut store = Self::with_capacity(delta.live_rows.max(1));
        store.apply_dirty_pages(delta)?;
        store.live_rows = delta.live_rows;
        store.clear_dirty_bits();
        Ok(store)
    }

    #[inline]
    pub fn raw_bytes(&self) -> &[u8] {
        let len = self.total_pages() * PAGE_SIZE;
        &self.bytes[..len]
    }

    #[inline]
    pub fn allocated_bytes(&self) -> usize {
        self.bytes.len() + self.dirty_bitmap.len() * 8
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extent_ring_lazy_cow_and_scatter_gather() {
        let mut pool = ExtentFreeList::default();
        let mut ring = ExtentRingBuf::new(256 * 1024);
        assert_eq!(ring.resident_bytes(), 0);

        let data: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(ring.write(&data, &mut pool), data.len());
        assert_eq!(ring.resident_extents(), 3);

        // CoW snapshot shares extents with 0 copies.
        let snap = ring.snapshot_cow();
        assert_eq!(snap.len, data.len());
        assert_eq!(snap.extents.len(), 3);
        assert!(ring.extents[0].is_shared());

        // Scatter-gather peek matches exactly across extent boundaries.
        let mut peeked = vec![0u8; 5000];
        assert_eq!(ring.peek_at_into(3000, &mut peeked), 5000);
        assert_eq!(&peeked[..], &data[3000..8000]);

        let mut gathered = Vec::new();
        let visited = ring.for_each_slice(1234, 6000, |s| gathered.extend_from_slice(s));
        assert_eq!(visited, 6000);
        assert_eq!(&gathered[..], &data[1234..7234]);

        // Writing into the last shared extent triggers CoW only on that extent.
        let more = vec![0xAAu8; 128];
        assert_eq!(ring.write(&more, &mut pool), 128);
        assert_eq!(ring.cow_copies(), 1);
        assert_eq!(snap.to_bytes(), data);

        // Consuming releases all extents cleanly.
        assert_eq!(ring.consume(ring.len(), &mut pool), data.len() + 128);
        assert_eq!(ring.resident_extents(), 0);
        assert!(ring.is_empty());
    }

    #[test]
    fn column_store_dirty_page_tracking_and_restore() {
        let mut col = ColumnStore::<64>::with_capacity(200);
        col.ensure_row(199);
        col.clear_dirty_bits();
        assert_eq!(col.dirty_page_count(), 0);

        // Row 0 is page 0; row 130 is page 2 (64 rows/page).
        col.row_bytes_mut(0)[0..4].copy_from_slice(&0x1122_3344u32.to_le_bytes());
        col.row_bytes_mut(130)[0..4].copy_from_slice(&0x5566_7788u32.to_le_bytes());
        assert_eq!(col.dirty_page_count(), 2);

        let mut delta = DirtyColumnPages::default();
        assert_eq!(col.snapshot_dirty_pages(&mut delta), 2);
        assert_eq!(delta.page_indices, vec![0, 2]);
        assert_eq!(col.dirty_page_count(), 0);

        let full = col.snapshot_all_pages();
        let restored = ColumnStore::<64>::restore_from_pages(&full).unwrap();
        assert_eq!(&restored.row_bytes(0)[0..4], &0x1122_3344u32.to_le_bytes());
        assert_eq!(
            &restored.row_bytes(130)[0..4],
            &0x5566_7788u32.to_le_bytes()
        );
    }
}
