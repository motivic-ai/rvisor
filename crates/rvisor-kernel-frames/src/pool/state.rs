use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rvisor_kernel_core::{HostRegion, RegionId};

use crate::PAGE_SIZE;
use crate::dirty::{DirtyPage, DirtyPageSet};
use crate::error::FrameError;
use crate::refcount::{PageRange, RangeRefCounts};

use super::ExtentId;

/// Backing memory region obtained from [`rvisor_kernel_core::Host`].
pub(super) struct BackingRegion {
    pub(super) host_region: HostRegion,
    /// Total 4 KiB pages covered by this backing region.
    pub(super) total_pages: u32,
    /// Total currently live (referenced) 4 KiB pages across all extents backed by this region.
    pub(super) live_pages: u32,
    /// Whether freed subranges in this region may be zeroed and recycled for
    /// future anonymous allocations (`true` for `alloc_backing`, `false` for `map_readonly_private`).
    pub(super) reusable: bool,
    /// Sorted, disjoint, coalesced free subranges within `[0, total_pages)` (empty if `!reusable`).
    pub(super) free_ranges: Vec<PageRange>,
    /// Pages `>= used_end` were never handed out, so they are still host zero-fill
    /// and uncommitted; reuse must not zero (and thereby commit) them.
    pub(super) used_end: u32,
    /// Fast summary flag indicating whether any bit in `dirty_bits` may be set.
    pub(super) has_dirty: AtomicBool,
    /// Lock-free atomic dirty bitmap: 1 bit per 4 KiB page (`dirty_bits[p / 64] & (1 << (p % 64))`).
    pub(super) dirty_bits: Box<[AtomicU64]>,
}

impl BackingRegion {
    pub(super) fn new(host_region: HostRegion, total_pages: u32, reusable: bool) -> Self {
        let words = (total_pages as usize).div_ceil(64).max(1);
        let dirty_bits: Box<[AtomicU64]> = (0..words).map(|_| AtomicU64::new(0)).collect();
        Self {
            host_region,
            total_pages,
            live_pages: total_pages,
            reusable,
            free_ranges: Vec::new(),
            used_end: total_pages,
            has_dirty: AtomicBool::new(false),
            dirty_bits,
        }
    }

    #[inline]
    pub(super) fn region_id(&self) -> RegionId {
        self.host_region.id
    }

    /// Returns a raw pointer to `region_byte_offset` inside this backing region.
    ///
    /// Caller must ensure `region_byte_offset + access_len <= self.host_region.len`.
    #[inline]
    pub(super) fn raw_ptr_at(&self, region_byte_offset: usize) -> *mut u8 {
        debug_assert!(region_byte_offset <= self.host_region.len);
        core::ptr::with_exposed_provenance_mut::<u8>(self.host_region.base)
            .wrapping_add(region_byte_offset)
    }

    /// Marks `[start_page, end_page)` dirty using the SeqCst write-then-flag protocol
    /// so concurrent `drain_dirty` calls can never miss a dirty page.
    pub(super) fn mark_pages_dirty(&self, start_page: u32, end_page: u32) {
        if start_page >= end_page {
            return;
        }
        debug_assert!(end_page <= self.total_pages);
        let mut p = start_page as usize;
        let end = end_page as usize;
        while p < end {
            let word_idx = p / 64;
            let bit_start = p % 64;
            let count = (end - p).min(64 - bit_start);
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << bit_start
            };
            self.dirty_bits[word_idx].fetch_or(mask, Ordering::SeqCst);
            p += count;
        }
        if !self.has_dirty.load(Ordering::SeqCst) {
            self.has_dirty.store(true, Ordering::SeqCst);
        }
    }

    /// Clears software dirty bits for `[start_page, end_page)`. Called under the
    /// exclusive `PoolState` write lock when recycled pages are zeroed for a brand-new
    /// extent, and under the shared `PoolState` read lock by
    /// [`super::ExtentPool::clear_slice_dirty`] when the caller excludes concurrent writers
    /// and drains on the range.
    pub(super) fn clear_pages_dirty(&self, start_page: u32, end_page: u32) {
        if start_page >= end_page {
            return;
        }
        let mut p = start_page as usize;
        let end = end_page as usize;
        while p < end {
            let word_idx = p / 64;
            let bit_start = p % 64;
            let count = (end - p).min(64 - bit_start);
            let mask = if count == 64 {
                u64::MAX
            } else {
                ((1u64 << count) - 1) << bit_start
            };
            self.dirty_bits[word_idx].fetch_and(!mask, Ordering::SeqCst);
            p += count;
        }
    }

    /// Non-destructive dirty bit check for a single region-relative page.
    #[inline]
    pub(super) fn is_page_dirty(&self, region_page: u32) -> bool {
        let p = region_page as usize;
        if p >= self.total_pages as usize {
            return false;
        }
        let word = self.dirty_bits[p / 64].load(Ordering::SeqCst);
        (word & (1u64 << (p % 64))) != 0
    }

    /// Drains all set dirty bits from this region into `out` and clears them.
    pub(super) fn drain_dirty_into(&self, out: &mut DirtyPageSet) {
        if !self.has_dirty.swap(false, Ordering::SeqCst) {
            return;
        }
        let region_id = self.region_id();
        let used_words = (self.used_end as usize)
            .div_ceil(64)
            .min(self.dirty_bits.len());
        for (word_idx, slot) in self.dirty_bits[..used_words].iter().enumerate() {
            let mut bits = slot.swap(0, Ordering::SeqCst);
            let base_page = (word_idx as u32) * 64;
            while bits != 0 {
                let tz = bits.trailing_zeros();
                let page = base_page + tz;
                if page < self.total_pages {
                    out.insert(DirtyPage::new(region_id, page));
                }
                bits &= bits - 1;
            }
        }
    }
}

/// Logical extent backed by a contiguous page range inside a [`BackingRegion`].
pub(super) struct ExtentEntry {
    pub(super) region_id: RegionId,
    /// Starting 4 KiB page index inside the backing region.
    pub(super) region_base_page: u32,
    /// Range reference counter over extent-relative pages `[0, page_count)`.
    pub(super) refs: RangeRefCounts,
}

impl ExtentEntry {
    #[inline]
    pub(super) fn byte_len(&self) -> u64 {
        (self.refs.capacity_pages() as u64) * (PAGE_SIZE as u64)
    }
}

pub(super) struct PoolState {
    pub(super) next_extent_id: u64,
    pub(super) regions: HashMap<RegionId, BackingRegion>,
    pub(super) extents: HashMap<ExtentId, ExtentEntry>,
    /// Best-fit index of reusable free subranges in live anonymous regions:
    /// `(free_len_pages, region_id, start_page)`.
    pub(super) free_index: BTreeSet<(u32, RegionId, u32)>,
    /// Total 4 KiB page capacity across all live reusable (anonymous) backing regions.
    pub(super) live_anon_slab_pages: u64,
    pub(super) live_frames: usize,
    pub(super) reclaimed_free_frames: usize,
    pub(super) host_allocs: u64,
    pub(super) host_readonly_maps: u64,
    pub(super) host_releases: u64,
    pub(super) reused_allocs: u64,
}

impl PoolState {
    pub(super) fn new() -> Self {
        Self {
            next_extent_id: 1,
            regions: HashMap::new(),
            extents: HashMap::new(),
            free_index: BTreeSet::new(),
            live_anon_slab_pages: 0,
            live_frames: 0,
            reclaimed_free_frames: 0,
            host_allocs: 0,
            host_readonly_maps: 0,
            host_releases: 0,
            reused_allocs: 0,
        }
    }

    pub(super) fn alloc_extent_id(&mut self) -> ExtentId {
        let id = ExtentId(self.next_extent_id);
        self.next_extent_id = self
            .next_extent_id
            .checked_add(1)
            .expect("ExtentId counter overflow");
        id
    }

    /// Inserts a freed range into a reusable anonymous backing region, coalescing
    /// with any adjacent free ranges and keeping `free_index` synchronized.
    pub(super) fn add_free_range(&mut self, region_id: RegionId, range: PageRange) {
        if range.is_empty() {
            return;
        }
        let region = self
            .regions
            .get_mut(&region_id)
            .expect("backing region must exist when inserting free range");
        debug_assert!(region.reusable);

        let mut merged_start = range.start;
        let mut merged_len = range.len;
        let pos = region
            .free_ranges
            .partition_point(|r| r.start < range.start);

        // Coalesce with right neighbor first so `pos` stays valid for left check.
        let mut remove_right = false;
        if pos < region.free_ranges.len() {
            let right = region.free_ranges[pos];
            if merged_start + merged_len == right.start {
                self.free_index.remove(&(right.len, region_id, right.start));
                merged_len += right.len;
                remove_right = true;
            }
        }
        if remove_right {
            region.free_ranges.remove(pos);
        }

        // Coalesce with left neighbor.
        if pos > 0 {
            let left = region.free_ranges[pos - 1];
            if left.start + left.len == merged_start {
                self.free_index.remove(&(left.len, region_id, left.start));
                merged_start = left.start;
                merged_len += left.len;
                region.free_ranges[pos - 1] = PageRange::new(merged_start, merged_len);
                self.free_index
                    .insert((merged_len, region_id, merged_start));
                self.reclaimed_free_frames += range.len as usize;
                return;
            }
        }

        region
            .free_ranges
            .insert(pos, PageRange::new(merged_start, merged_len));
        self.free_index
            .insert((merged_len, region_id, merged_start));
        self.reclaimed_free_frames += range.len as usize;
    }

    /// Best-fit carve of `page_count` pages from a live anonymous backing region's free list
    /// whose starting page is a multiple of `align_pages` (`1` for any page).
    ///
    /// Returns `(region, start_page, host_region, dirty_pages)`, where only the first
    /// `dirty_pages` pages were ever handed out before and need zeroing.
    pub(super) fn take_free_range_aligned(
        &mut self,
        page_count: u32,
        align_pages: u32,
    ) -> Option<(RegionId, u32, HostRegion, u32)> {
        let &(free_len, region_id, start_page) = if align_pages <= 1 {
            self.free_index
                .range((page_count, RegionId(0), 0)..)
                .next()?
        } else {
            self.free_index
                .range((page_count, RegionId(0), 0)..)
                .find(|&&(_, _, sp)| sp.is_multiple_of(align_pages))?
        };

        self.free_index.remove(&(free_len, region_id, start_page));
        let region = self
            .regions
            .get_mut(&region_id)
            .expect("indexed free range must belong to live region");
        let idx = region
            .free_ranges
            .binary_search_by_key(&start_page, |r| r.start)
            .expect("free_index must mirror region.free_ranges");

        if free_len == page_count {
            region.free_ranges.remove(idx);
        } else {
            let rem_start = start_page + page_count;
            let rem_len = free_len - page_count;
            region.free_ranges[idx] = PageRange::new(rem_start, rem_len);
            self.free_index.insert((rem_len, region_id, rem_start));
        }

        self.reclaimed_free_frames -= page_count as usize;
        region.live_pages += page_count;
        self.live_frames += page_count as usize;
        self.reused_allocs += 1;

        let used_pages = region.used_end.saturating_sub(start_page).min(page_count);
        region.used_end = region.used_end.max(start_page + page_count);
        Some((region_id, start_page, region.host_region, used_pages))
    }

    /// Removes all free-list entries belonging to a region that is about to be released.
    pub(super) fn remove_region_free_ranges(
        &mut self,
        region_id: RegionId,
        free_ranges: &[PageRange],
    ) {
        for r in free_ranges {
            let removed = self.free_index.remove(&(r.len, region_id, r.start));
            debug_assert!(removed);
            self.reclaimed_free_frames -= r.len as usize;
        }
    }
}

#[inline]
pub(super) fn checked_page_bytes(page_count: u32) -> Result<usize, FrameError> {
    if page_count == 0 {
        return Err(FrameError::InvalidLength);
    }
    (page_count as usize)
        .checked_mul(PAGE_SIZE)
        .ok_or(FrameError::InvalidLength)
}

#[inline]
pub(super) fn validate_host_region(
    region: HostRegion,
    required_len: usize,
) -> Result<(), FrameError> {
    if region.base == 0 || !region.base.is_multiple_of(8) || region.len < required_len {
        return Err(FrameError::InvalidHostRegion);
    }
    if region.base.checked_add(region.len).is_none() {
        return Err(FrameError::InvalidHostRegion);
    }
    Ok(())
}
