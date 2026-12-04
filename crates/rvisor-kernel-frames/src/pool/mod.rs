//! Host-backed extent allocator, range reference counting, software dirty
//! tracking, and non-faulting guest memory primitives.

mod access;
mod dirty;
mod state;
#[cfg(test)]
mod tests;

use std::sync::atomic::Ordering;
use std::sync::{Mutex, RwLock};

use rvisor_kernel_core::{ExtentRun, RegionId, host, try_host};

use crate::dirty::DirtyPageSet;
use crate::error::FrameError;
use crate::raw_mem::raw_zero_guest;
use crate::refcount::{DecOutcome, PageRange, RangeRefCounts};
use crate::{HUGEPAGE_BYTES, HUGEPAGE_PAGES, PAGE_SIZE};

use state::{BackingRegion, ExtentEntry, PoolState, checked_page_bytes, validate_host_region};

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
    /// Number of active [`rvisor_kernel_core::HostRegion`] backings currently held from `Host`.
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
    /// Optional minimum slab size (in 4 KiB pages, clamped to `>= 512` = 2 MiB) at which
    /// newly allocated anonymous slabs opt into [`rvisor_kernel_core::Host::alloc_backing_hugepage`]
    /// and 512-page-aligned multi-MiB carving. `None` by default so sparse 4 KiB workloads
    /// keep standard 4 KiB backing granularity.
    hugepage_slab_min_pages: Option<u32>,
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
            hugepage_slab_min_pages: None,
            detached_dirty: Mutex::new(DirtyPageSet::new()),
        }
    }

    /// Opts large anonymous backing slabs (`>= min_pages`, clamped to `>= 512` = 2 MiB) into
    /// [`rvisor_kernel_core::Host::alloc_backing_hugepage`] and 512-page (2 MiB) aligned
    /// carving for 2 MiB-multiple allocations.
    ///
    /// Intended for known-dense workloads such as multi-GiB GPU checkpoint backing so the
    /// initial small/control slab stays 4 KiB-granular while dense multi-MiB slabs can map
    /// 2 MiB PMDs end-to-end.
    pub fn with_hugepage_slab_min_pages(mut self, min_pages: u32) -> Self {
        self.hugepage_slab_min_pages = Some(min_pages.max(512));
        self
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

    /// Number of live [`rvisor_kernel_core::HostRegion`]s currently held from `Host`.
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
        let align_pages = if self.hugepage_slab_min_pages.is_some()
            && page_count >= 512
            && page_count.is_multiple_of(512)
        {
            512
        } else {
            1
        };
        let (reused, live_anon_slab_pages) = {
            let mut state = self.state.write().expect("ExtentPool lock poisoned");
            match state.take_free_range_aligned(page_count, align_pages) {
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
        let use_hugepage = self
            .hugepage_slab_min_pages
            .is_some_and(|min| alloc_pages >= min);
        let host_region = if use_hugepage {
            host().alloc_backing_hugepage(alloc_bytes)?
        } else {
            host().alloc_backing(alloc_bytes)?
        };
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

    /// Allocates a zero-initialized anonymous extent intended for large, dense data
    /// (for example bulk-restored snapshot/GPU checkpoint backing).
    ///
    /// Identical to [`Self::alloc_extent`] for allocations smaller than [`HUGEPAGE_PAGES`]
    /// (2 MiB), preserving baseline sparse RSS and 4 KiB dirty-page granularity. For
    /// allocations of at least 2 MiB, issues a best-effort [`Self::advise_hugepage_slice`]
    /// hint on the maximal 2 MiB-aligned interior subrange.
    pub fn alloc_dense_extent(&self, page_count: u32) -> Result<ExtentSlice, FrameError> {
        let slice = self.alloc_extent(page_count)?;
        if page_count >= HUGEPAGE_PAGES {
            let _ = self.advise_hugepage_slice(slice);
        }
        Ok(slice)
    }

    /// Best-effort `MADV_HUGEPAGE` opt-in for the maximal 2 MiB-aligned interior subrange
    /// of `slice`.
    ///
    /// Returns `true` if a 2 MiB-aligned range (both host VA `base + offset` and backing
    /// `offset` aligned to [`HUGEPAGE_BYTES`], length `>= HUGEPAGE_BYTES`) was passed to
    /// [`rvisor_kernel_core::Host::advise_hugepage`]. Always returns `false` without
    /// calling into `Host` for slices smaller than [`HUGEPAGE_PAGES`] or unaligned regions.
    pub fn advise_hugepage_slice(&self, slice: ExtentSlice) -> bool {
        if slice.page_count < HUGEPAGE_PAGES {
            return false;
        }
        let target = {
            let state = self.state.read().expect("ExtentPool lock poisoned");
            let Some(entry) = state.extents.get(&slice.extent) else {
                return false;
            };
            if !entry
                .refs
                .is_range_resident(slice.start_page, slice.page_count)
            {
                return false;
            }
            let Some(region) = state.regions.get(&entry.region_id) else {
                return false;
            };
            if !region.host_region.base.is_multiple_of(HUGEPAGE_BYTES) {
                return false;
            }
            let Some(abs_start_page) = entry.region_base_page.checked_add(slice.start_page) else {
                return false;
            };
            let Some(abs_end_page) = abs_start_page.checked_add(slice.page_count) else {
                return false;
            };
            let Some(byte_start) = (abs_start_page as usize).checked_mul(PAGE_SIZE) else {
                return false;
            };
            let Some(byte_end) = (abs_end_page as usize).checked_mul(PAGE_SIZE) else {
                return false;
            };
            if byte_end > region.host_region.len {
                return false;
            }
            let Some(aligned_start) = byte_start.checked_next_multiple_of(HUGEPAGE_BYTES) else {
                return false;
            };
            let aligned_end = byte_end & !(HUGEPAGE_BYTES - 1);
            if aligned_end <= aligned_start {
                return false;
            }
            (entry.region_id, aligned_start, aligned_end - aligned_start)
        };
        host().advise_hugepage(target.0, target.1, target.2);
        true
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
