//! Host-backed extent allocator, range reference counting, software dirty
//! tracking, and non-faulting guest memory primitives.

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, RwLock};

use rvisor_kernel_core::{DirtyFrames, ExtentRun, HostRegion, RegionId, host, try_host};

use crate::dirty::{DirtyPage, DirtyPageSet};
use crate::error::{FrameError, GuestAccessError};
use crate::raw_mem::{
    raw_atomic_load_u32, raw_atomic_load_u64, raw_atomic_store_u32, raw_atomic_store_u64,
    raw_cas_u32, raw_cas_u64, raw_copy_from_guest, raw_copy_guest_to_guest, raw_copy_to_guest,
    raw_read_u8, raw_read_u16, raw_read_u32, raw_read_u64, raw_write_u8, raw_write_u16,
    raw_write_u32, raw_write_u64, raw_zero_guest,
};
use crate::refcount::{DecOutcome, PageRange, RangeRefCounts};
use crate::{PAGE_SHIFT, PAGE_SIZE};

/// Unique identifier for an extent managed by an [`ExtentPool`].
///
/// Plain `Copy` value (never a heap pointer or table lock guard) so higher
/// kernel crates (`rvisor-kernel-mm`) can store it directly in plain-data
/// mapping tables.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Ord, PartialOrd)]
#[repr(transparent)]
pub struct ExtentId(pub u64);

/// Plain descriptor for a contiguous subrange of 4 KiB pages within an extent.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct ExtentSlice {
    pub extent: ExtentId,
    pub start_page: u32,
    pub page_count: u32,
}

impl ExtentSlice {
    #[inline]
    pub const fn new(extent: ExtentId, start_page: u32, page_count: u32) -> Self {
        Self {
            extent,
            start_page,
            page_count,
        }
    }

    /// Exclusive end page index (`start_page + page_count`).
    #[inline]
    pub const fn end_page(self) -> Option<u32> {
        self.start_page.checked_add(self.page_count)
    }

    /// Byte offset of `start_page` from page 0 of `self.extent`.
    #[inline]
    pub const fn byte_offset(self) -> u64 {
        (self.start_page as u64) * (PAGE_SIZE as u64)
    }

    /// Length of this slice in bytes.
    #[inline]
    pub const fn byte_len(self) -> u64 {
        (self.page_count as u64) * (PAGE_SIZE as u64)
    }

    /// Returns a sub-slice starting at `rel_start_page` (relative to `self.start_page`)
    /// spanning `page_count` pages.
    pub fn subrange(self, rel_start_page: u32, page_count: u32) -> Result<Self, FrameError> {
        let rel_end = rel_start_page
            .checked_add(page_count)
            .ok_or(FrameError::OutOfBounds)?;
        if rel_end > self.page_count {
            return Err(FrameError::OutOfBounds);
        }
        let start_page = self
            .start_page
            .checked_add(rel_start_page)
            .ok_or(FrameError::OutOfBounds)?;
        Ok(Self {
            extent: self.extent,
            start_page,
            page_count,
        })
    }

    /// Splits `self` at `rel_page` into `(left, right)`.
    pub fn split_at(self, rel_page: u32) -> Result<(Self, Self), FrameError> {
        if rel_page > self.page_count {
            return Err(FrameError::OutOfBounds);
        }
        let left = Self {
            extent: self.extent,
            start_page: self.start_page,
            page_count: rel_page,
        };
        let right = Self {
            extent: self.extent,
            start_page: self
                .start_page
                .checked_add(rel_page)
                .ok_or(FrameError::OutOfBounds)?,
            page_count: self.page_count - rel_page,
        };
        Ok((left, right))
    }
}

/// Snapshot of live accounting and lifetime counters for an [`ExtentPool`].
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct PoolStats {
    /// Total live (refcount >= 1) 4 KiB frames across all extents.
    pub live_frames: usize,
    /// Total unreferenced 4 KiB frames held in live anonymous backing regions
    /// and immediately available for reuse without a new `Host::alloc_backing` call.
    pub reclaimed_free_frames: usize,
    /// Number of active extents with at least one referenced page.
    pub live_extents: usize,
    /// Number of active [`HostRegion`] backings currently held from `Host`.
    pub live_regions: usize,
    /// Cumulative `Host::alloc_backing` calls issued by this pool.
    pub host_allocs: u64,
    /// Cumulative `Host::map_readonly_private` calls issued by this pool.
    pub host_readonly_maps: u64,
    /// Cumulative `Host::release_region` calls issued by this pool.
    pub host_releases: u64,
    /// Cumulative allocations satisfied from reclaimed free subranges.
    pub reused_allocs: u64,
}

/// Backing memory region obtained from [`rvisor_kernel_core::Host`].
struct BackingRegion {
    host_region: HostRegion,
    /// Total 4 KiB pages covered by this backing region.
    total_pages: u32,
    /// Total currently live (referenced) 4 KiB pages across all extents backed by this region.
    live_pages: u32,
    /// Whether freed subranges in this region may be zeroed and recycled for
    /// future anonymous allocations (`true` for `alloc_backing`, `false` for `map_readonly_private`).
    reusable: bool,
    /// Sorted, disjoint, coalesced free subranges within `[0, total_pages)` (empty if `!reusable`).
    free_ranges: Vec<PageRange>,
    /// Pages `>= used_end` were never handed out, so they are still host zero-fill
    /// and uncommitted; reuse must not zero (and thereby commit) them.
    used_end: u32,
    /// Fast summary flag indicating whether any bit in `dirty_bits` may be set.
    has_dirty: AtomicBool,
    /// Lock-free atomic dirty bitmap: 1 bit per 4 KiB page (`dirty_bits[p / 64] & (1 << (p % 64))`).
    dirty_bits: Box<[AtomicU64]>,
}

impl BackingRegion {
    fn new(host_region: HostRegion, total_pages: u32, reusable: bool) -> Self {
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
    fn region_id(&self) -> RegionId {
        self.host_region.id
    }

    /// Returns a raw pointer to `region_byte_offset` inside this backing region.
    ///
    /// Caller must ensure `region_byte_offset + access_len <= self.host_region.len`.
    #[inline]
    fn raw_ptr_at(&self, region_byte_offset: usize) -> *mut u8 {
        debug_assert!(region_byte_offset <= self.host_region.len);
        core::ptr::with_exposed_provenance_mut::<u8>(self.host_region.base)
            .wrapping_add(region_byte_offset)
    }

    /// Marks `[start_page, end_page)` dirty using the SeqCst write-then-flag protocol
    /// so concurrent `drain_dirty` calls can never miss a dirty page.
    fn mark_pages_dirty(&self, start_page: u32, end_page: u32) {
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
    /// [`ExtentPool::clear_slice_dirty`] when the caller excludes concurrent writers
    /// and drains on the range.
    fn clear_pages_dirty(&self, start_page: u32, end_page: u32) {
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
    fn is_page_dirty(&self, region_page: u32) -> bool {
        let p = region_page as usize;
        if p >= self.total_pages as usize {
            return false;
        }
        let word = self.dirty_bits[p / 64].load(Ordering::SeqCst);
        (word & (1u64 << (p % 64))) != 0
    }

    /// Drains all set dirty bits from this region into `out` and clears them.
    fn drain_dirty_into(&self, out: &mut DirtyPageSet) {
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
struct ExtentEntry {
    region_id: RegionId,
    /// Starting 4 KiB page index inside the backing region.
    region_base_page: u32,
    /// Range reference counter over extent-relative pages `[0, page_count)`.
    refs: RangeRefCounts,
}

impl ExtentEntry {
    #[inline]
    fn byte_len(&self) -> u64 {
        (self.refs.capacity_pages() as u64) * (PAGE_SIZE as u64)
    }
}

struct PoolState {
    next_extent_id: u64,
    regions: HashMap<RegionId, BackingRegion>,
    extents: HashMap<ExtentId, ExtentEntry>,
    /// Best-fit index of reusable free subranges in live anonymous regions:
    /// `(free_len_pages, region_id, start_page)`.
    free_index: BTreeSet<(u32, RegionId, u32)>,
    /// Total 4 KiB page capacity across all live reusable (anonymous) backing regions.
    live_anon_slab_pages: u64,
    live_frames: usize,
    reclaimed_free_frames: usize,
    host_allocs: u64,
    host_readonly_maps: u64,
    host_releases: u64,
    reused_allocs: u64,
}

impl PoolState {
    fn new() -> Self {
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

    fn alloc_extent_id(&mut self) -> ExtentId {
        let id = ExtentId(self.next_extent_id);
        self.next_extent_id = self
            .next_extent_id
            .checked_add(1)
            .expect("ExtentId counter overflow");
        id
    }

    /// Inserts a freed range into a reusable anonymous backing region, coalescing
    /// with any adjacent free ranges and keeping `free_index` synchronized.
    fn add_free_range(&mut self, region_id: RegionId, range: PageRange) {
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

    /// Best-fit carve of `page_count` pages from a live anonymous backing region's free list.
    ///
    /// Returns `(region, start_page, host_region, dirty_pages)`, where only the first
    /// `dirty_pages` pages were ever handed out before and need zeroing.
    fn take_free_range(&mut self, page_count: u32) -> Option<(RegionId, u32, HostRegion, u32)> {
        let &(free_len, region_id, start_page) = self
            .free_index
            .range((page_count, RegionId(0), 0)..)
            .next()?;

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
    fn remove_region_free_ranges(&mut self, region_id: RegionId, free_ranges: &[PageRange]) {
        for r in free_ranges {
            let removed = self.free_index.remove(&(r.len, region_id, r.start));
            debug_assert!(removed);
            self.reclaimed_free_frames -= r.len as usize;
        }
    }
}

/// Thread-safe guest memory extent manager over [`rvisor_kernel_core::Host`].
///
/// Manages:
/// - Anonymous and read-only-private backing regions via `rvisor_kernel_core::host()` (Rule H1).
/// - 4 KiB page-granularity range reference counting with immediate subrange reclamation.
/// - Plain [`ExtentRun`] descriptors for `Platform::map`.
/// - Non-faulting raw-pointer guest reads, writes, atomics, CAS, and bulk copies.
/// - Per-4 KiB-page software dirty tracking for every warden write.
/// - Clean teardown releasing all remaining Host regions on drop.
pub struct ExtentPool {
    state: RwLock<PoolState>,
    /// Minimum anonymous backing region allocation size in 4 KiB pages (`1` by default;
    /// wardens typically configure `512` = 2 MiB slabs to avoid per-page `memfd` FDs).
    min_slab_pages: u32,
    /// Maximum anonymous backing region allocation size in 4 KiB pages. When greater than
    /// `min_slab_pages`, each new anonymous slab grows logarithmically with total live
    /// anonymous slab capacity (`min -> min -> 2*min -> 4*min -> ...`) up to this cap.
    max_slab_pages: u32,
    /// Dirty pages flushed from backing regions that were fully released before `drain_dirty`.
    /// Lock ordering: always acquired strictly after `state` (or alone), never before `state`.
    detached_dirty: Mutex<DirtyPageSet>,
}

impl Default for ExtentPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtentPool {
    /// Creates an empty extent pool backed by the process-wide [`rvisor_kernel_core::host()`].
    pub fn new() -> Self {
        Self::with_min_slab_pages(1)
    }

    /// Creates an extent pool that slab-allocates fixed-size anonymous backing regions of
    /// at least `min_slab_pages` 4 KiB pages (clamped to `>= 1`), placing the excess pages
    /// onto the reusable free list so page-by-page demand faults carve from existing host
    /// regions instead of creating one `memfd` FD per 4 KiB page.
    pub fn with_min_slab_pages(min_slab_pages: u32) -> Self {
        Self::with_slab_pages_range(min_slab_pages, min_slab_pages)
    }

    /// Creates an extent pool that grows anonymous backing slabs logarithmically from
    /// `min_slab_pages` up to `max_slab_pages` 4 KiB pages (clamping `min >= 1` and
    /// `max >= min`).
    ///
    /// When `max_slab_pages > min_slab_pages`, each new anonymous slab is sized from the
    /// pool's current live anonymous slab capacity (`min -> min -> 2*min -> 4*min -> ... -> max`),
    /// capping host `memfd` FDs, host mappings, and KVM memslots for large working sets while
    /// keeping small sandboxes at `min_slab_pages` and shrinking back down automatically when
    /// large slabs are released. Untouched tail pages past `used_end` stay sparse and uncommitted.
    pub fn with_slab_pages_range(min_slab_pages: u32, max_slab_pages: u32) -> Self {
        let min_slab_pages = min_slab_pages.max(1);
        let max_slab_pages = max_slab_pages.max(min_slab_pages);
        Self {
            state: RwLock::new(PoolState::new()),
            min_slab_pages,
            max_slab_pages,
            detached_dirty: Mutex::new(DirtyPageSet::new()),
        }
    }

    /// Target slab size (in 4 KiB pages) for the next anonymous backing allocation given
    /// the current total capacity across live anonymous backing regions.
    #[inline]
    fn next_slab_pages(&self, live_anon_slab_pages: u64) -> u32 {
        if self.min_slab_pages == self.max_slab_pages || live_anon_slab_pages == 0 {
            return self.min_slab_pages;
        }
        let target = live_anon_slab_pages
            .checked_next_power_of_two()
            .unwrap_or(u64::MAX);
        target.clamp(
            u64::from(self.min_slab_pages),
            u64::from(self.max_slab_pages),
        ) as u32
    }

    /// Returns a snapshot of current frame/extent/region accounting and lifetime counters.
    pub fn stats(&self) -> PoolStats {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        PoolStats {
            live_frames: state.live_frames,
            reclaimed_free_frames: state.reclaimed_free_frames,
            live_extents: state.extents.len(),
            live_regions: state.regions.len(),
            host_allocs: state.host_allocs,
            host_readonly_maps: state.host_readonly_maps,
            host_releases: state.host_releases,
            reused_allocs: state.reused_allocs,
        }
    }

    /// Number of currently live (refcount >= 1) 4 KiB frames in this pool.
    #[inline]
    pub fn live_frames(&self) -> usize {
        self.state
            .read()
            .expect("ExtentPool lock poisoned")
            .live_frames
    }

    /// Number of live [`HostRegion`]s currently held from `Host`.
    #[inline]
    pub fn live_regions(&self) -> usize {
        self.state
            .read()
            .expect("ExtentPool lock poisoned")
            .regions
            .len()
    }

    /// Allocates a zero-initialized anonymous extent of `page_count` 4 KiB pages.
    ///
    /// Reuses a reclaimed free subrange from a live anonymous region if one fits
    /// (zeroing its bytes before returning); otherwise allocates a fresh shareable
    /// backing region via `rvisor_kernel_core::host().alloc_backing(...)`.
    pub fn alloc_extent(&self, page_count: u32) -> Result<ExtentSlice, FrameError> {
        let byte_len = checked_page_bytes(page_count)?;

        // Fast path: check if a reclaimed anonymous subrange can satisfy this allocation.
        let (reused, live_anon_slab_pages) = {
            let mut state = self.state.write().expect("ExtentPool lock poisoned");
            match state.take_free_range(page_count) {
                Some(r) => (Some(r), 0),
                None => (None, state.live_anon_slab_pages),
            }
        };

        if let Some((region_id, start_page, host_region, used_pages)) = reused {
            let byte_offset = (start_page as usize) * PAGE_SIZE;
            let dst_ptr = core::ptr::with_exposed_provenance_mut::<u8>(host_region.base)
                .wrapping_add(byte_offset);
            let zero_len = (used_pages as usize) * PAGE_SIZE;
            debug_assert!(zero_len <= byte_len);
            // SAFETY: `region.live_pages` was already incremented under `state.write()`,
            // preventing `region_id` from being released; `[start_page, start_page + page_count)`
            // was removed from the free list and has no published ExtentId yet; `host_region.base`
            // is 8-byte aligned and `zero_len <= byte_len` is a multiple of 4096 (hence of 8).
            // Pages past `used_pages` were never handed out and are still host zero-fill.
            unsafe { raw_zero_guest(dst_ptr, zero_len) };

            let mut state = self.state.write().expect("ExtentPool lock poisoned");
            if let Some(region) = state.regions.get(&region_id) {
                region.clear_pages_dirty(start_page, start_page + page_count);
            }
            let extent = state.alloc_extent_id();
            state.extents.insert(
                extent,
                ExtentEntry {
                    region_id,
                    region_base_page: start_page,
                    refs: RangeRefCounts::new(page_count),
                },
            );
            return Ok(ExtentSlice::new(extent, 0, page_count));
        }

        // Slow path: allocate a fresh zero-initialized shareable backing region from Host with NO lock held.
        let target_slab_pages = self.next_slab_pages(live_anon_slab_pages);
        let alloc_pages = page_count.max(target_slab_pages);
        let alloc_bytes = checked_page_bytes(alloc_pages)?;
        let host_region = host().alloc_backing(alloc_bytes)?;
        if let Err(err) = validate_host_region(host_region, alloc_bytes) {
            let _ = host().release_region(host_region.id);
            return Err(err);
        }

        let mut state = self.state.write().expect("ExtentPool lock poisoned");
        let region_id = host_region.id;
        let extent = state.alloc_extent_id();
        let mut region = BackingRegion::new(host_region, alloc_pages, true);
        region.live_pages = page_count;
        region.used_end = page_count;
        state.regions.insert(region_id, region);
        state.live_anon_slab_pages += u64::from(alloc_pages);
        if alloc_pages > page_count {
            state.add_free_range(
                region_id,
                PageRange::new(page_count, alloc_pages - page_count),
            );
        }
        state.extents.insert(
            extent,
            ExtentEntry {
                region_id,
                region_base_page: 0,
                refs: RangeRefCounts::new(page_count),
            },
        );
        state.live_frames += page_count as usize;
        state.host_allocs += 1;
        Ok(ExtentSlice::new(extent, 0, page_count))
    }

    /// Maps `page_count` 4 KiB pages privately (copy-on-write) from read-only
    /// source `source_id` at byte offset `source_offset` via
    /// `rvisor_kernel_core::host().map_readonly_private(...)`.
    pub fn map_readonly_private(
        &self,
        source_id: u64,
        source_offset: u64,
        page_count: u32,
    ) -> Result<ExtentSlice, FrameError> {
        let byte_len = checked_page_bytes(page_count)?;

        let host_region = host().map_readonly_private(source_id, source_offset, byte_len)?;
        if let Err(err) = validate_host_region(host_region, byte_len) {
            let _ = host().release_region(host_region.id);
            return Err(err);
        }

        let mut state = self.state.write().expect("ExtentPool lock poisoned");
        let region_id = host_region.id;
        let extent = state.alloc_extent_id();
        state.regions.insert(
            region_id,
            BackingRegion::new(host_region, page_count, false),
        );
        state.extents.insert(
            extent,
            ExtentEntry {
                region_id,
                region_base_page: 0,
                refs: RangeRefCounts::new(page_count),
            },
        );
        state.live_frames += page_count as usize;
        state.host_readonly_maps += 1;
        Ok(ExtentSlice::new(extent, 0, page_count))
    }

    /// Converts a resident [`ExtentSlice`] into a plain [`ExtentRun`] descriptor
    /// suitable for [`rvisor_kernel_core::Platform::map`].
    pub fn extent_run(&self, slice: ExtentSlice) -> Result<ExtentRun, FrameError> {
        if slice.page_count == 0 {
            return Err(FrameError::InvalidLength);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let abs_page = (entry.region_base_page as u64) + (slice.start_page as u64);
        Ok(ExtentRun {
            region: region.region_id(),
            offset: abs_page * (PAGE_SIZE as u64),
            len: (slice.page_count as u64) * (PAGE_SIZE as u64),
        })
    }

    /// Warden-side host address of the first byte of a resident `slice`.
    ///
    /// The address stays valid for as long as the caller holds a reference on
    /// `slice` (see [`Self::share_range`]); writes through it bypass software
    /// dirty tracking.
    pub fn host_ptr(&self, slice: ExtentSlice) -> Result<*mut u8, FrameError> {
        if slice.page_count == 0 {
            return Err(FrameError::InvalidLength);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let page = entry.region_base_page as usize + slice.start_page as usize;
        Ok(region.raw_ptr_at(page * PAGE_SIZE))
    }

    /// Returns the host memory behind `slice` (`Host::discard_pages`); the pages read as
    /// zero afterwards. The caller holds a reference, knows the pages are zero, and must
    /// guarantee no writer reaches them in place meanwhile. A reference alone does not
    /// (`MmManager::write_file` writes a clean, shared page-cache extent in place).
    pub fn discard_zero_pages(&self, slice: ExtentSlice) -> Result<(), FrameError> {
        let (region, page) = {
            let state = self.state.read().expect("ExtentPool lock poisoned");
            let entry = state
                .extents
                .get(&slice.extent)
                .ok_or(FrameError::NotResident)?;
            if !entry
                .refs
                .is_range_resident(slice.start_page, slice.page_count)
            {
                return Err(FrameError::NotResident);
            }
            (entry.region_id, entry.region_base_page + slice.start_page)
        };
        host().discard_pages(region, page as usize, slice.page_count as usize)?;
        Ok(())
    }

    /// Increments the reference count by 1 for every page in `slice`, allowing a
    /// second holder (e.g., after `fork` or shared mapping) to reference the range.
    pub fn share_range(&self, slice: ExtentSlice) -> Result<ExtentSlice, FrameError> {
        let mut state = self.state.write().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get_mut(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        entry.refs.inc_range(slice.start_page, slice.page_count)?;
        Ok(slice)
    }

    /// Decrements the reference count by 1 for every page in `slice`.
    ///
    /// Any subrange whose reference count drops to `0` is immediately reclaimed
    /// (marked non-resident, subtracted from `live_frames`, and returned to the
    /// reusable free-range pool for anonymous regions). When the last live page
    /// of a backing region is released, the region is immediately returned to the
    /// host via `rvisor_kernel_core::host().release_region(...)` with no lock held.
    pub fn release_range(&self, slice: ExtentSlice) -> Result<DecOutcome, FrameError> {
        let (outcome, region_to_release) = {
            let mut state = self.state.write().expect("ExtentPool lock poisoned");
            let (region_id, region_base_page, outcome) = {
                let entry = state
                    .extents
                    .get_mut(&slice.extent)
                    .ok_or(FrameError::NotResident)?;
                let outcome = entry.refs.dec_range(slice.start_page, slice.page_count)?;
                (entry.region_id, entry.region_base_page, outcome)
            };

            if outcome.remaining_live == 0 {
                state.extents.remove(&slice.extent);
            }

            let mut release_region_id = None;
            if outcome.freed_pages > 0 {
                state.live_frames -= outcome.freed_pages as usize;
                let (reusable, region_now_empty) = {
                    let region = state
                        .regions
                        .get_mut(&region_id)
                        .expect("extent must reference live backing region");
                    region.live_pages -= outcome.freed_pages;
                    (region.reusable, region.live_pages == 0)
                };

                if region_now_empty {
                    let region = state
                        .regions
                        .remove(&region_id)
                        .expect("backing region must exist");
                    if region.reusable {
                        state.live_anon_slab_pages -= u64::from(region.total_pages);
                    }
                    state.remove_region_free_ranges(region_id, &region.free_ranges);
                    // Preserve any undrained dirty pages before releasing the region.
                    if region.has_dirty.load(Ordering::SeqCst) {
                        let mut detached = self
                            .detached_dirty
                            .lock()
                            .expect("detached_dirty lock poisoned");
                        region.drain_dirty_into(&mut detached);
                    }
                    state.host_releases += 1;
                    release_region_id = Some(region_id);
                } else if reusable {
                    for freed in &outcome.freed_ranges {
                        let abs_range = PageRange::new(region_base_page + freed.start, freed.len);
                        state.add_free_range(region_id, abs_range);
                    }
                }
            }

            (outcome, release_region_id)
        };

        // Call Host::release_region outside `self.state` write lock.
        if let Some(rid) = region_to_release {
            host().release_region(rid)?;
        }

        Ok(outcome)
    }

    /// Returns `true` if every page in `slice` is currently resident (refcount >= 1).
    pub fn is_resident(&self, slice: ExtentSlice) -> bool {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let Some(entry) = state.extents.get(&slice.extent) else {
            return false;
        };
        entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
    }

    /// Returns `true` if any page in `slice` currently has `refcount > 1` (shared; requires CoW break before writing).
    pub fn is_shared(&self, slice: ExtentSlice) -> bool {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let Some(entry) = state.extents.get(&slice.extent) else {
            return false;
        };
        entry
            .refs
            .is_range_shared(slice.start_page, slice.page_count)
    }

    /// Returns the current reference count of extent-relative `page` (`0` if unreferenced or unknown).
    pub fn page_refcount(&self, extent: ExtentId, page: u32) -> u32 {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let Some(entry) = state.extents.get(&extent) else {
            return 0;
        };
        entry.refs.page_refcount(page)
    }

    /// Returns the number of currently live (referenced) pages in `extent` (`0` if released/unknown).
    pub fn extent_live_pages(&self, extent: ExtentId) -> u32 {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        state
            .extents
            .get(&extent)
            .map_or(0, |entry| entry.refs.live_pages())
    }

    /// Resolves `(extent, rel_page)` to its canonical [`DirtyPage`] identity `(RegionId, region_page)`.
    pub fn dirty_page_for(&self, extent: ExtentId, rel_page: u32) -> Result<DirtyPage, FrameError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state.extents.get(&extent).ok_or(FrameError::NotResident)?;
        if !entry.refs.is_range_resident(rel_page, 1) {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        Ok(DirtyPage::new(
            region.region_id(),
            entry.region_base_page + rel_page,
        ))
    }

    /// Explicitly marks every 4 KiB page covered by `slice` dirty in the software
    /// dirty bitmap.
    ///
    /// Used by `rvisor-kernel-mm` whenever a guest fault installs or upgrades a
    /// writable mapping in-place on an existing extent (e.g., breaking snapshot
    /// write-protection after `FrozenExtentHold` drops on platforms without
    /// hardware dirty tracking such as `PtracePlatform` / `SeccompTrapPlatform`).
    pub fn mark_slice_dirty(&self, slice: ExtentSlice) -> Result<(), FrameError> {
        if slice.page_count == 0 {
            return Ok(());
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let abs_start = entry.region_base_page + slice.start_page;
        let abs_end = abs_start + slice.page_count;
        region.mark_pages_dirty(abs_start, abs_end);
        Ok(())
    }

    /// Clears software dirty bits for every 4 KiB page covered by `slice` (software
    /// tracking only — not hardware dirty tracking or `detached_dirty`). The caller
    /// must exclude concurrent writers and `drain_dirty` calls on `slice`.
    pub fn clear_slice_dirty(&self, slice: ExtentSlice) -> Result<(), FrameError> {
        if slice.page_count == 0 {
            return Ok(());
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let entry = state
            .extents
            .get(&slice.extent)
            .ok_or(FrameError::NotResident)?;
        if !entry
            .refs
            .is_range_resident(slice.start_page, slice.page_count)
        {
            return Err(FrameError::NotResident);
        }
        let region = state
            .regions
            .get(&entry.region_id)
            .ok_or(FrameError::NotResident)?;
        let abs_start = entry.region_base_page + slice.start_page;
        let abs_end = abs_start + slice.page_count;
        region.clear_pages_dirty(abs_start, abs_end);
        Ok(())
    }

    /// Non-destructive check of whether `(extent, rel_page)` is currently marked dirty
    /// in the software dirty set.
    pub fn is_page_dirty(&self, extent: ExtentId, rel_page: u32) -> bool {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let Some(entry) = state.extents.get(&extent) else {
            return false;
        };
        if !entry.refs.is_range_resident(rel_page, 1) {
            return false;
        }
        let Some(region) = state.regions.get(&entry.region_id) else {
            return false;
        };
        region.is_page_dirty(entry.region_base_page + rel_page)
    }

    /// Drains and returns every 4 KiB page written by the warden since the last drain,
    /// clearing the software dirty tracker cleanly for the next snapshot/migration pass.
    pub fn drain_dirty(&self) -> DirtyPageSet {
        let mut out = DirtyPageSet::new();
        {
            let state = self.state.read().expect("ExtentPool lock poisoned");
            for region in state.regions.values() {
                region.drain_dirty_into(&mut out);
            }
            let mut detached = self
                .detached_dirty
                .lock()
                .expect("detached_dirty lock poisoned");
            if !detached.is_empty() {
                out.merge(&detached);
                detached.clear();
            }
        }
        out
    }

    /// Drains the software dirty set and merges a platform-native [`DirtyFrames`] log
    /// (e.g., from `Platform::take_dirty`) in one pass.
    pub fn drain_dirty_with_platform(&self, platform_dirty: Option<&DirtyFrames>) -> DirtyPageSet {
        let mut set = self.drain_dirty();
        if let Some(frames) = platform_dirty {
            set.merge_platform_frames(frames);
        }
        set
    }

    // ========================================================================
    // Non-faulting single-fetch guest reads and writes (u8 / u16 / u32 / u64)
    // ========================================================================

    /// Non-faulting single-fetch load of `u8` at `offset` in `extent`.
    pub fn read_u8(&self, extent: ExtentId, offset: u64) -> Result<u8, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 1)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and page residency for 1 byte at `resolved.ptr`.
        Ok(unsafe { raw_read_u8(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u16` at `offset` in `extent`.
    pub fn read_u16(&self, extent: ExtentId, offset: u64) -> Result<u16, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 2)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 2 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u16(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u32` at `offset` in `extent`.
    pub fn read_u32(&self, extent: ExtentId, offset: u64) -> Result<u32, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 4 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u32(resolved.ptr) })
    }

    /// Non-faulting single-fetch load of `u64` at `offset` in `extent`.
    pub fn read_u64(&self, extent: ExtentId, offset: u64) -> Result<u64, GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 8 bytes at `resolved.ptr`.
        Ok(unsafe { raw_read_u64(resolved.ptr) })
    }

    /// Non-faulting single-fetch store of `u8` at `offset` in `extent`, marking the
    /// touched 4 KiB page dirty.
    pub fn write_u8(&self, extent: ExtentId, offset: u64, val: u8) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 1)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 1 byte at `resolved.ptr`.
        unsafe { raw_write_u8(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u16` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u16(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u16,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 2)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 2 bytes at `resolved.ptr`.
        unsafe { raw_write_u16(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u32` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u32,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 4 bytes at `resolved.ptr`.
        unsafe { raw_write_u32(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting single-fetch store of `u64` at `offset` in `extent`, marking all
    /// touched 4 KiB page(s) dirty.
    pub fn write_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u64,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // bounds and residency for 8 bytes at `resolved.ptr`.
        unsafe { raw_write_u64(resolved.ptr, val) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    // ========================================================================
    // Non-faulting aligned atomic loads, stores, and CAS (futex / guest atomics)
    // ========================================================================

    /// Non-faulting aligned atomic `u32` load.
    ///
    /// Returns [`GuestAccessError::Misaligned`] if `offset % 4 != 0`, or
    /// [`GuestAccessError::WouldFault`] if non-resident or out of bounds.
    pub fn load_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        ordering: Ordering,
    ) -> Result<u32, GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned,
        // so `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        Ok(unsafe { raw_atomic_load_u32(resolved.ptr, ordering) })
    }

    /// Non-faulting aligned atomic `u64` load.
    ///
    /// Returns [`GuestAccessError::Misaligned`] if `offset % 8 != 0`, or
    /// [`GuestAccessError::WouldFault`] if non-resident or out of bounds.
    pub fn load_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        ordering: Ordering,
    ) -> Result<u64, GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned,
        // so `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        Ok(unsafe { raw_atomic_load_u64(resolved.ptr, ordering) })
    }

    /// Non-faulting aligned atomic `u32` store, marking the touched 4 KiB page dirty.
    pub fn store_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u32,
        ordering: Ordering,
    ) -> Result<(), GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        unsafe { raw_atomic_store_u32(resolved.ptr, val, ordering) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting aligned atomic `u64` store, marking the touched 4 KiB page dirty.
    pub fn store_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        val: u64,
        ordering: Ordering,
    ) -> Result<(), GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        unsafe { raw_atomic_store_u64(resolved.ptr, val, ordering) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Non-faulting aligned atomic `u32` compare-and-swap (for futex and guest atomics).
    ///
    /// Returns `Ok(Ok(prev))` if the exchange succeeded (marking the touched 4 KiB
    /// page dirty), `Ok(Err(actual))` if the value did not match `expected` (leaving
    /// memory and the dirty set untouched), or `Err(GuestAccessError)`.
    pub fn cas_u32(
        &self,
        extent: ExtentId,
        offset: u64,
        expected: u32,
        new: u32,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Result<u32, u32>, GuestAccessError> {
        if !offset.is_multiple_of(4) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 4)?;
        // SAFETY: `offset % 4 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 4-byte aligned and resident for 4 bytes while `state.read()` is held.
        let cas_result = unsafe { raw_cas_u32(resolved.ptr, expected, new, success, failure) };
        if cas_result.is_ok() {
            resolved
                .region
                .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        }
        Ok(cas_result)
    }

    /// Non-faulting aligned atomic `u64` compare-and-swap.
    ///
    /// Marks the touched 4 KiB page dirty if and only if the exchange succeeds.
    pub fn cas_u64(
        &self,
        extent: ExtentId,
        offset: u64,
        expected: u64,
        new: u64,
        success: Ordering,
        failure: Ordering,
    ) -> Result<Result<u64, u64>, GuestAccessError> {
        if !offset.is_multiple_of(8) {
            return Err(GuestAccessError::Misaligned);
        }
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, 8)?;
        // SAFETY: `offset % 8 == 0` and validated backing base is 8-byte aligned;
        // `resolved.ptr` is 8-byte aligned and resident for 8 bytes while `state.read()` is held.
        let cas_result = unsafe { raw_cas_u64(resolved.ptr, expected, new, success, failure) };
        if cas_result.is_ok() {
            resolved
                .region
                .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        }
        Ok(cas_result)
    }

    // ========================================================================
    // Non-faulting out-of-line bulk copy and extent-level copy
    // ========================================================================

    /// Non-faulting bulk copy from resident guest extent memory into warden buffer `dst`.
    ///
    /// Validates the entire range before copying and returns
    /// [`GuestAccessError::WouldFault`] if any byte is non-resident or out of bounds.
    pub fn copy_from_guest(
        &self,
        extent: ExtentId,
        offset: u64,
        dst: &mut [u8],
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, dst.len())?;
        if dst.is_empty() {
            return Ok(());
        }
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // all pages covering `[offset, offset + dst.len())` are resident and in bounds;
        // `dst` is an exclusively borrowed warden slice non-overlapping with guest backing.
        unsafe { raw_copy_from_guest(dst.as_mut_ptr(), resolved.ptr, dst.len()) };
        Ok(())
    }

    /// Non-faulting bulk copy from warden buffer `src` into resident guest extent memory,
    /// marking every touched 4 KiB page in the software dirty set.
    ///
    /// Validates the entire range before writing; on [`GuestAccessError::WouldFault`],
    /// neither guest memory nor the software dirty set is modified.
    pub fn copy_to_guest(
        &self,
        extent: ExtentId,
        offset: u64,
        src: &[u8],
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let resolved = resolve_access(&state, extent, offset, src.len())?;
        if src.is_empty() {
            return Ok(());
        }
        // SAFETY: `state.read()` pins the backing region; `resolve_access` verified
        // all pages covering `[offset, offset + src.len())` are resident and in bounds;
        // `src` is a warden slice non-overlapping with guest backing.
        unsafe { raw_copy_to_guest(resolved.ptr, src.as_ptr(), src.len()) };
        resolved
            .region
            .mark_pages_dirty(resolved.abs_start_page, resolved.abs_end_page);
        Ok(())
    }

    /// Extent-level byte copy from `(src_extent, src_offset)` to `(dst_extent, dst_offset)`
    /// for `len` bytes, marking every written 4 KiB destination page in the software dirty set.
    ///
    /// Supports both distinct extents and overlapping ranges within the same extent.
    /// Validates both source and destination residency completely before copying; on
    /// [`GuestAccessError::WouldFault`], destination memory and the dirty set remain untouched.
    pub fn copy_extent(
        &self,
        src_extent: ExtentId,
        src_offset: u64,
        dst_extent: ExtentId,
        dst_offset: u64,
        len: usize,
    ) -> Result<(), GuestAccessError> {
        let state = self.state.read().expect("ExtentPool lock poisoned");
        let src = resolve_access(&state, src_extent, src_offset, len)?;
        let dst = resolve_access(&state, dst_extent, dst_offset, len)?;
        if len == 0 {
            return Ok(());
        }
        // SAFETY: `state.read()` pins both backing regions; `resolve_access` verified
        // bounds and residency of both `src` and `dst` for `len` bytes; `raw_copy_guest_to_guest`
        // handles arbitrary overlap safely without forming Rust slice references.
        unsafe { raw_copy_guest_to_guest(dst.ptr, src.ptr, len) };
        dst.region
            .mark_pages_dirty(dst.abs_start_page, dst.abs_end_page);
        Ok(())
    }

    /// Convenience helper for CoW breaking: allocates a fresh private extent of
    /// `src.page_count` pages, copies all resident bytes from `src` into the new
    /// extent (marking every destination page dirty), and returns the new [`ExtentSlice`].
    ///
    /// If `src` is not resident, returns `Err(FrameError::NotResident)` without leaking
    /// the destination extent.
    pub fn duplicate_slice(&self, src: ExtentSlice) -> Result<ExtentSlice, FrameError> {
        if src.page_count == 0 {
            return Err(FrameError::InvalidLength);
        }
        if !self.is_resident(src) {
            return Err(FrameError::NotResident);
        }
        let dst = self.alloc_extent(src.page_count)?;
        let byte_len = checked_page_bytes(src.page_count)?;
        if let Err(_access_err) =
            self.copy_extent(src.extent, src.byte_offset(), dst.extent, 0, byte_len)
        {
            let _ = self.release_range(dst);
            return Err(FrameError::NotResident);
        }
        Ok(dst)
    }
}

impl Drop for ExtentPool {
    fn drop(&mut self) {
        let regions: Vec<RegionId> = match self.state.get_mut() {
            Ok(state) => state.regions.drain().map(|(id, _)| id).collect(),
            Err(poisoned) => poisoned
                .into_inner()
                .regions
                .drain()
                .map(|(id, _)| id)
                .collect(),
        };
        if !regions.is_empty()
            && let Some(h) = try_host()
        {
            for id in regions {
                let _ = h.release_region(id);
            }
        }
    }
}

struct ResolvedAccess<'a> {
    region: &'a BackingRegion,
    ptr: *mut u8,
    abs_start_page: u32,
    abs_end_page: u32,
}

#[inline]
fn resolve_access<'a>(
    state: &'a PoolState,
    extent: ExtentId,
    offset: u64,
    len: usize,
) -> Result<ResolvedAccess<'a>, GuestAccessError> {
    let entry = state
        .extents
        .get(&extent)
        .ok_or(GuestAccessError::WouldFault)?;
    let byte_len = entry.byte_len();
    let len_u64 = len as u64;
    let end = offset
        .checked_add(len_u64)
        .ok_or(GuestAccessError::WouldFault)?;
    if end > byte_len {
        return Err(GuestAccessError::WouldFault);
    }

    let region = state
        .regions
        .get(&entry.region_id)
        .ok_or(GuestAccessError::WouldFault)?;

    if len == 0 {
        // Still require the extent to exist and offset <= byte_len; do not mark any page dirty.
        let region_byte_offset = ((entry.region_base_page as usize) * PAGE_SIZE)
            .checked_add(offset as usize)
            .ok_or(GuestAccessError::WouldFault)?;
        return Ok(ResolvedAccess {
            region,
            ptr: region.raw_ptr_at(region_byte_offset),
            abs_start_page: entry.region_base_page,
            abs_end_page: entry.region_base_page,
        });
    }

    let start_page = (offset >> PAGE_SHIFT) as u32;
    let last_byte_page = ((end - 1) >> PAGE_SHIFT) as u32;
    let page_count = last_byte_page - start_page + 1;
    if !entry.refs.is_range_resident(start_page, page_count) {
        return Err(GuestAccessError::WouldFault);
    }

    let region_byte_offset = ((entry.region_base_page as usize) * PAGE_SIZE)
        .checked_add(offset as usize)
        .ok_or(GuestAccessError::WouldFault)?;
    let end_region_byte = region_byte_offset
        .checked_add(len)
        .ok_or(GuestAccessError::WouldFault)?;
    if end_region_byte > region.host_region.len {
        return Err(GuestAccessError::WouldFault);
    }

    let abs_start_page = entry.region_base_page + start_page;
    let abs_end_page = abs_start_page + page_count;

    Ok(ResolvedAccess {
        region,
        ptr: region.raw_ptr_at(region_byte_offset),
        abs_start_page,
        abs_end_page,
    })
}

#[inline]
fn checked_page_bytes(page_count: u32) -> Result<usize, FrameError> {
    if page_count == 0 {
        return Err(FrameError::InvalidLength);
    }
    (page_count as usize)
        .checked_mul(PAGE_SIZE)
        .ok_or(FrameError::InvalidLength)
}

#[inline]
fn validate_host_region(region: HostRegion, required_len: usize) -> Result<(), FrameError> {
    if region.base == 0 || !region.base.is_multiple_of(8) || region.len < required_len {
        return Err(FrameError::InvalidHostRegion);
    }
    if region.base.checked_add(region.len).is_none() {
        return Err(FrameError::InvalidHostRegion);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::alloc::{Layout, alloc_zeroed, dealloc};
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    use rvisor_kernel_core::{Host, HostError, HostRegion, RegionId, with_scoped_host};

    use super::*;

    fn unit_host() -> &'static UnitPoolHost {
        static HOST: OnceLock<UnitPoolHost> = OnceLock::new();
        HOST.get_or_init(UnitPoolHost::new)
    }

    struct OwnedBuf {
        ptr: *mut u8,
        layout: Layout,
    }

    // SAFETY: Exclusively owned heap allocation freed only on region release/drop.
    unsafe impl Send for OwnedBuf {}
    // SAFETY: Guest memory operations synchronize via `ExtentPool` locks/atomics.
    unsafe impl Sync for OwnedBuf {}

    impl Drop for OwnedBuf {
        fn drop(&mut self) {
            // SAFETY: Matches `alloc_zeroed(self.layout)` in `UnitPoolHost::alloc_backing`.
            unsafe { dealloc(self.ptr, self.layout) };
        }
    }

    struct UnitPoolHost {
        next_id: AtomicU64,
        regions: Mutex<HashMap<RegionId, OwnedBuf>>,
    }

    impl UnitPoolHost {
        fn new() -> Self {
            Self {
                next_id: AtomicU64::new(1),
                regions: Mutex::new(HashMap::new()),
            }
        }
    }

    impl Host for UnitPoolHost {
        fn page_size(&self) -> usize {
            PAGE_SIZE
        }
        fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
            let pages = len.div_ceil(PAGE_SIZE);
            let actual = pages.checked_mul(PAGE_SIZE).ok_or(HostError::OutOfMemory)?;
            let layout =
                Layout::from_size_align(actual, PAGE_SIZE).map_err(|_| HostError::OutOfMemory)?;
            // SAFETY: `actual >= PAGE_SIZE` and alignment is a power of two.
            let ptr = unsafe { alloc_zeroed(layout) };
            if ptr.is_null() {
                return Err(HostError::OutOfMemory);
            }
            let base = ptr.expose_provenance();
            let id = RegionId(self.next_id.fetch_add(1, Ordering::Relaxed));
            self.regions
                .lock()
                .unwrap()
                .insert(id, OwnedBuf { ptr, layout });
            Ok(HostRegion {
                id,
                base,
                len: actual,
            })
        }
        fn alloc_backing(&self, len: usize) -> Result<HostRegion, HostError> {
            self.alloc_region(len)
        }
        fn map_readonly_private(&self, _: u64, _: u64, _: usize) -> Result<HostRegion, HostError> {
            Err(HostError::Unsupported)
        }
        fn release_region(&self, region: RegionId) -> Result<(), HostError> {
            self.regions
                .lock()
                .unwrap()
                .remove(&region)
                .map(|_| ())
                .ok_or(HostError::NotFound)
        }
        fn discard_pages(&self, _: RegionId, _: usize, _: usize) -> Result<(), HostError> {
            Ok(())
        }
        fn dirty_pages(
            &self,
            _: RegionId,
            _: usize,
            _: usize,
            bitmap_out: &mut [u64],
        ) -> Result<usize, HostError> {
            bitmap_out.fill(0);
            Ok(0)
        }
        fn fill_random(&self, buf: &mut [u8]) -> Result<(), HostError> {
            buf.fill(0);
            Ok(())
        }
        fn monotonic_nanos(&self) -> u64 {
            0
        }
        fn boottime_nanos(&self) -> u64 {
            0
        }
        fn realtime_nanos(&self) -> u64 {
            0
        }
        fn write_console(&self, _: &[u8]) {}
    }

    #[test]
    fn with_min_slab_pages_carves_reuses_and_reclaims_cleanly() {
        with_scoped_host(unit_host(), || {
            // `0` clamps safely to `1`.
            let clamped = ExtentPool::with_min_slab_pages(0);
            let s0 = clamped.alloc_extent(1).unwrap();
            assert_eq!(clamped.stats().host_allocs, 1);
            assert_eq!(clamped.stats().reclaimed_free_frames, 0);
            clamped.release_range(s0).unwrap();
            assert_eq!(clamped.stats().live_regions, 0);

            // Slab of 16 pages: first 1-page alloc makes 1 host alloc and leaves 15 free frames.
            let slab = ExtentPool::with_min_slab_pages(16);
            let mut slices = Vec::new();
            slices.push(slab.alloc_extent(1).unwrap());
            let st1 = slab.stats();
            assert_eq!(st1.host_allocs, 1);
            assert_eq!(st1.live_regions, 1);
            assert_eq!(st1.live_frames, 1);
            assert_eq!(st1.reclaimed_free_frames, 15);
            assert_eq!(st1.reused_allocs, 0);

            // Next 15 1-page allocs carve from the same slab with ZERO additional host allocs!
            for _ in 0..15 {
                slices.push(slab.alloc_extent(1).unwrap());
            }
            let st2 = slab.stats();
            assert_eq!(st2.host_allocs, 1);
            assert_eq!(st2.live_regions, 1);
            assert_eq!(st2.live_frames, 16);
            assert_eq!(st2.reclaimed_free_frames, 0);
            assert_eq!(st2.reused_allocs, 15);

            // Releasing all 16 slices releases the entire backing region back to Host.
            for sl in slices {
                slab.release_range(sl).unwrap();
            }
            let st3 = slab.stats();
            assert_eq!(st3.live_frames, 0);
            assert_eq!(st3.live_regions, 0);
            assert_eq!(st3.reclaimed_free_frames, 0);
            assert_eq!(st3.host_releases, 1);
        });
    }

    #[test]
    fn mark_slice_dirty_tracks_exact_subranges_and_rejects_nonresident() {
        with_scoped_host(unit_host(), || {
            let pool = ExtentPool::with_min_slab_pages(8);
            let ext = pool.alloc_extent(6).unwrap();

            // Freshly allocated extent starts clean.
            for p in 0..6u32 {
                assert!(!pool.is_page_dirty(ext.extent, p));
            }

            // Zero-length slice is a no-op.
            pool.mark_slice_dirty(ExtentSlice::new(ext.extent, 0, 0))
                .unwrap();
            assert!(pool.drain_dirty().is_empty());

            // Mark interior subrange `[2, 5)` dirty.
            let sub = ext.subrange(2, 3).unwrap();
            pool.mark_slice_dirty(sub).unwrap();
            for p in 0..6u32 {
                assert_eq!(pool.is_page_dirty(ext.extent, p), (2..5).contains(&p));
            }

            // `drain_dirty` returns the exact 3 marked `DirtyPage`s and clears bits.
            let drained = pool.drain_dirty();
            assert_eq!(drained.len(), 3);
            for p in 2..5u32 {
                let dp = pool.dirty_page_for(ext.extent, p).unwrap();
                assert!(drained.contains(dp));
                assert!(!pool.is_page_dirty(ext.extent, p));
            }
            assert!(pool.drain_dirty().is_empty());

            // Releasing `[2, 4)` makes `mark_slice_dirty` reject any non-resident subrange.
            pool.release_range(ext.subrange(2, 2).unwrap()).unwrap();
            assert_eq!(
                pool.mark_slice_dirty(ext.subrange(1, 2).unwrap()),
                Err(FrameError::NotResident)
            );
            assert_eq!(
                pool.mark_slice_dirty(ExtentSlice::new(ExtentId(999_999), 0, 1)),
                Err(FrameError::NotResident)
            );

            // Clean up remaining resident pages.
            pool.release_range(ext.subrange(0, 2).unwrap()).unwrap();
            pool.release_range(ext.subrange(4, 2).unwrap()).unwrap();
            assert_eq!(pool.live_frames(), 0);
        });
    }

    #[test]
    fn clear_slice_dirty_clears_exact_subrange_and_rejects_nonresident() {
        with_scoped_host(unit_host(), || {
            let pool = ExtentPool::with_min_slab_pages(8);
            let ext = pool.alloc_extent(6).unwrap();

            pool.mark_slice_dirty(ext).unwrap();
            pool.clear_slice_dirty(ExtentSlice::new(ext.extent, 0, 0))
                .unwrap();
            pool.clear_slice_dirty(ext.subrange(2, 3).unwrap()).unwrap();

            for p in 0..6u32 {
                assert_eq!(pool.is_page_dirty(ext.extent, p), !(2..5).contains(&p));
            }
            let drained = pool.drain_dirty();
            assert_eq!(drained.len(), 3);
            for p in [0u32, 1, 5] {
                assert!(drained.contains(pool.dirty_page_for(ext.extent, p).unwrap()));
            }
            for p in 2..5u32 {
                assert!(!drained.contains(pool.dirty_page_for(ext.extent, p).unwrap()));
            }

            pool.release_range(ext.subrange(2, 2).unwrap()).unwrap();
            assert_eq!(
                pool.clear_slice_dirty(ext.subrange(1, 2).unwrap()),
                Err(FrameError::NotResident)
            );
            assert_eq!(
                pool.clear_slice_dirty(ExtentSlice::new(ExtentId(999_999), 0, 1)),
                Err(FrameError::NotResident)
            );

            pool.release_range(ext.subrange(0, 2).unwrap()).unwrap();
            pool.release_range(ext.subrange(4, 2).unwrap()).unwrap();
            assert_eq!(pool.live_frames(), 0);
        });
    }

    #[test]
    fn with_slab_pages_range_doubles_to_cap_and_shrinks_on_release() {
        with_scoped_host(unit_host(), || {
            // Clamping: min=0 -> 1, max < min -> min.
            let clamped = ExtentPool::with_slab_pages_range(0, 0);
            assert_eq!(clamped.min_slab_pages, 1);
            assert_eq!(clamped.max_slab_pages, 1);
            let inverted = ExtentPool::with_slab_pages_range(16, 4);
            assert_eq!(inverted.min_slab_pages, 16);
            assert_eq!(inverted.max_slab_pages, 16);

            // Growing range [4, 32] pages:
            // Expected slab sequence: 4, 4, 8, 16, 32, 32 (cumulative: 4, 8, 16, 32, 64, 96).
            let pool = ExtentPool::with_slab_pages_range(4, 32);
            let mut slices = Vec::new();
            let mut slab_sizes = Vec::new();
            let mut prev_cap = 0usize;

            for _ in 0..96 {
                let before_allocs = pool.stats().host_allocs;
                slices.push(pool.alloc_extent(1).unwrap());
                let st = pool.stats();
                if st.host_allocs > before_allocs {
                    let cap = st.live_frames + st.reclaimed_free_frames;
                    slab_sizes.push(cap - prev_cap);
                    prev_cap = cap;
                }
            }
            assert_eq!(slab_sizes, vec![4, 4, 8, 16, 32, 32]);
            assert_eq!(pool.stats().live_regions, 6);
            assert_eq!(pool.stats().live_frames, 96);
            assert_eq!(pool.stats().reclaimed_free_frames, 0);

            // Verify `live_anon_slab_pages` matches total slab capacity.
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 96);

            // Release the last 64 slices (the two 32-page slabs) so `live_anon_slab_pages` drops to 32.
            for sl in slices.drain(32..) {
                pool.release_range(sl).unwrap();
            }
            assert_eq!(pool.stats().live_regions, 4);
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 32);

            // Release all remaining slices: live_anon_slab_pages drops to 0.
            for sl in slices.drain(..) {
                pool.release_range(sl).unwrap();
            }
            let st_empty = pool.stats();
            assert_eq!(st_empty.live_frames, 0);
            assert_eq!(st_empty.live_regions, 0);
            assert_eq!(st_empty.reclaimed_free_frames, 0);
            assert_eq!(st_empty.host_releases, 6);
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 0);

            // Next allocation after full release restarts at `min_slab_pages` (4), NOT `max` (32).
            let fresh = pool.alloc_extent(1).unwrap();
            let st_fresh = pool.stats();
            assert_eq!(st_fresh.live_regions, 1);
            assert_eq!(st_fresh.live_frames + st_fresh.reclaimed_free_frames, 4);
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 4);

            // Sparse tail invariant: only page 0 was handed out, so `used_end == 1`.
            {
                let state = pool.state.read().unwrap();
                let region = state.regions.values().next().unwrap();
                assert_eq!(region.total_pages, 4);
                assert_eq!(region.used_end, 1);
            }

            // Dropping the pool with a live slice releases all regions cleanly.
            let _ = fresh;
            drop(pool);
        });
    }

    #[test]
    fn with_min_slab_pages_keeps_fixed_slab_size() {
        with_scoped_host(unit_host(), || {
            let pool = ExtentPool::with_min_slab_pages(8);
            let mut slices = Vec::new();
            let mut slab_sizes = Vec::new();
            let mut prev_cap = 0usize;

            for _ in 0..32 {
                let before_allocs = pool.stats().host_allocs;
                slices.push(pool.alloc_extent(1).unwrap());
                let st = pool.stats();
                if st.host_allocs > before_allocs {
                    let cap = st.live_frames + st.reclaimed_free_frames;
                    slab_sizes.push(cap - prev_cap);
                    prev_cap = cap;
                }
            }
            assert_eq!(slab_sizes, vec![8, 8, 8, 8]);
            assert_eq!(pool.stats().live_regions, 4);

            for sl in slices {
                pool.release_range(sl).unwrap();
            }
            assert_eq!(pool.stats().live_frames, 0);
            assert_eq!(pool.stats().live_regions, 0);
        });
    }

    #[test]
    fn with_slab_pages_range_handles_oversized_alloc_and_dirty_drain() {
        with_scoped_host(unit_host(), || {
            let pool = ExtentPool::with_slab_pages_range(4, 32);
            // Oversized single alloc (40 pages > max 32) allocates 40 pages directly.
            let big = pool.alloc_extent(40).unwrap();
            assert_eq!(pool.stats().live_regions, 1);
            assert_eq!(pool.stats().live_frames, 40);
            assert_eq!(pool.stats().reclaimed_free_frames, 0);
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 40);

            // Next slab is clamped to max=32 (next_power_of_two(40)=64 -> clamped to 32).
            let small = pool.alloc_extent(1).unwrap();
            assert_eq!(pool.stats().live_regions, 2);
            assert_eq!(pool.stats().reclaimed_free_frames, 31);
            assert_eq!(pool.state.read().unwrap().live_anon_slab_pages, 72);

            // Write to page 0 of `small` and verify `drain_dirty` finds it despite sparse tail.
            pool.write_u64(small.extent, 0, 0xDEAD_BEEF).unwrap();
            let drained = pool.drain_dirty();
            assert_eq!(drained.len(), 1);
            assert!(drained.contains(pool.dirty_page_for(small.extent, 0).unwrap()));

            pool.release_range(big).unwrap();
            pool.release_range(small).unwrap();
            assert_eq!(pool.live_frames(), 0);
            assert_eq!(pool.live_regions(), 0);
        });
    }
}
