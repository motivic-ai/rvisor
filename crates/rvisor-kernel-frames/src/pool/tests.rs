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
    hugepage_allocs: AtomicU64,
    regions: Mutex<HashMap<RegionId, OwnedBuf>>,
}

impl UnitPoolHost {
    fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            hugepage_allocs: AtomicU64::new(0),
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

    fn alloc_backing_hugepage(&self, len: usize) -> Result<HostRegion, HostError> {
        self.hugepage_allocs.fetch_add(1, Ordering::Relaxed);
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

struct HugepageRecordingHost {
    next_id: AtomicU64,
    align: usize,
    regions: Mutex<HashMap<RegionId, OwnedBuf>>,
    advised: Mutex<Vec<(RegionId, usize, usize)>>,
}

impl HugepageRecordingHost {
    fn new(align: usize) -> &'static Self {
        Box::leak(Box::new(Self {
            next_id: AtomicU64::new(1),
            align,
            regions: Mutex::new(HashMap::new()),
            advised: Mutex::new(Vec::new()),
        }))
    }

    fn take_advised(&self) -> Vec<(RegionId, usize, usize)> {
        std::mem::take(&mut *self.advised.lock().unwrap())
    }
}

impl Host for HugepageRecordingHost {
    fn page_size(&self) -> usize {
        PAGE_SIZE
    }

    fn alloc_region(&self, len: usize) -> Result<HostRegion, HostError> {
        let actual = len
            .div_ceil(PAGE_SIZE)
            .checked_mul(PAGE_SIZE)
            .ok_or(HostError::OutOfMemory)?;
        let alloc_size = if self.align == PAGE_SIZE {
            // Allocate an extra page if needed so we can intentionally offset by 4 KiB
            // when testing non-2 MiB-aligned host mappings.
            actual + PAGE_SIZE
        } else {
            actual
        };
        let layout =
            Layout::from_size_align(alloc_size, self.align).map_err(|_| HostError::OutOfMemory)?;
        // SAFETY: `alloc_size > 0` and `self.align` is a power of two >= PAGE_SIZE.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(HostError::OutOfMemory);
        }
        let mut base = ptr.expose_provenance();
        if self.align == PAGE_SIZE && base.is_multiple_of(HUGEPAGE_BYTES) {
            base += PAGE_SIZE;
        }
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
        _: &mut [u64],
    ) -> Result<usize, HostError> {
        Ok(0)
    }

    fn advise_hugepage(&self, region: RegionId, offset: usize, len: usize) {
        self.advised.lock().unwrap().push((region, offset, len));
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
fn selective_hugepage_opt_in_skips_sparse_and_advises_aligned_dense_slices() {
    let host = HugepageRecordingHost::new(HUGEPAGE_BYTES);
    with_scoped_host(host, || {
        let pool = ExtentPool::with_slab_pages_range(HUGEPAGE_PAGES, HUGEPAGE_PAGES * 4);

        // Sparse `alloc_extent` MUST NEVER invoke `advise_hugepage`, even at >= 2 MiB.
        let sparse_small = pool.alloc_extent(1).unwrap();
        let sparse_2m = pool.alloc_extent(HUGEPAGE_PAGES).unwrap();
        assert!(host.take_advised().is_empty());

        // `alloc_dense_extent` below 2 MiB MUST NOT invoke `advise_hugepage`.
        let dense_small = pool.alloc_dense_extent(HUGEPAGE_PAGES - 1).unwrap();
        assert!(host.take_advised().is_empty());

        // `alloc_dense_extent` at 2 MiB on a 2 MiB-aligned host region advises `[0, 2 MiB)`.
        let dense_2m = pool.alloc_dense_extent(HUGEPAGE_PAGES).unwrap();
        let calls = host.take_advised();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].1, 0);
        assert_eq!(calls[0].2, HUGEPAGE_BYTES);

        // Unaligned interior subrange of a 6 MiB dense extent advises only the aligned 2 MiB core.
        let dense_6m = pool.alloc_dense_extent(HUGEPAGE_PAGES * 3).unwrap();
        let _ = host.take_advised();
        let interior = dense_6m.subrange(1, HUGEPAGE_PAGES * 3 - 2).unwrap();
        assert!(pool.advise_hugepage_slice(interior));
        let sub_calls = host.take_advised();
        assert_eq!(sub_calls.len(), 1);
        assert_eq!(sub_calls[0].1, HUGEPAGE_BYTES);
        assert_eq!(sub_calls[0].2, HUGEPAGE_BYTES);

        // Out-of-bounds or released slices MUST NOT advise neighboring slab pages.
        let oob = ExtentSlice::new(dense_2m.extent, 0, HUGEPAGE_PAGES * 2);
        assert!(!pool.advise_hugepage_slice(oob));
        assert!(host.take_advised().is_empty());

        for sl in [sparse_small, sparse_2m, dense_small, dense_2m, dense_6m] {
            pool.release_range(sl).unwrap();
        }
        assert!(!pool.advise_hugepage_slice(dense_2m));
        assert!(host.take_advised().is_empty());
        assert_eq!(pool.live_frames(), 0);
    });
}

#[test]
fn advise_hugepage_slice_is_noop_when_host_region_base_is_not_2m_aligned() {
    let host = HugepageRecordingHost::new(PAGE_SIZE);
    with_scoped_host(host, || {
        let pool = ExtentPool::new();
        let dense = pool.alloc_dense_extent(HUGEPAGE_PAGES * 2).unwrap();
        assert!(host.take_advised().is_empty());
        assert!(!pool.advise_hugepage_slice(dense));
        assert!(host.take_advised().is_empty());
        pool.release_range(dense).unwrap();
    });
}

#[test]
fn with_hugepage_slab_min_pages_gates_large_slabs_and_aligns_2m_carves() {
    let host = Box::leak(Box::new(UnitPoolHost::new()));
    with_scoped_host(host, || {
        // Default pool never invokes `alloc_backing_hugepage`.
        let default_pool = ExtentPool::with_slab_pages_range(512, 2048);
        let d0 = default_pool.alloc_extent(512).unwrap();
        let d1 = default_pool.alloc_extent(512).unwrap();
        let d2 = default_pool.alloc_extent(512).unwrap();
        assert_eq!(host.hugepage_allocs.load(Ordering::Relaxed), 0);
        for s in [d0, d1, d2] {
            default_pool.release_range(s).unwrap();
        }

        // Opt-in pool (threshold = 1024 pages = 4 MiB):
        // - Slab 1 (2 MiB = 512p) and Slab 2 (2 MiB = 512p) stay on `alloc_backing`.
        // - Slab 3 (4 MiB = 1024p) opts into `alloc_backing_hugepage`.
        let hp_pool =
            ExtentPool::with_slab_pages_range(512, 2048).with_hugepage_slab_min_pages(1024);
        let s_small = hp_pool.alloc_extent(1).unwrap(); // triggers 512p slab 1 (unaligned tail [1..512))
        assert_eq!(host.hugepage_allocs.load(Ordering::Relaxed), 0);

        // Requesting 512 pages must NOT carve from unaligned offset 1; it allocates slab 2 (512p) at offset 0.
        let s_2m_a = hp_pool.alloc_extent(512).unwrap();
        assert_eq!(hp_pool.extent_run(s_2m_a).unwrap().offset, 0);
        assert_eq!(host.hugepage_allocs.load(Ordering::Relaxed), 0);

        // Next 512p allocation grows slab 3 to 1024p (>= threshold) -> calls `alloc_backing_hugepage`!
        let s_2m_b = hp_pool.alloc_extent(512).unwrap();
        assert_eq!(host.hugepage_allocs.load(Ordering::Relaxed), 1);
        assert_eq!(hp_pool.extent_run(s_2m_b).unwrap().offset, 0);

        // Second 512p allocation reuses aligned second half of slab 3 at page 512 (2 MiB offset).
        let s_2m_c = hp_pool.alloc_extent(512).unwrap();
        assert_eq!(host.hugepage_allocs.load(Ordering::Relaxed), 1);
        assert_eq!(
            hp_pool.extent_run(s_2m_c).unwrap().offset,
            512 * PAGE_SIZE as u64
        );

        for s in [s_small, s_2m_a, s_2m_b, s_2m_c] {
            hp_pool.release_range(s).unwrap();
        }
        assert_eq!(hp_pool.live_frames(), 0);
        assert_eq!(hp_pool.live_regions(), 0);
    });
}
