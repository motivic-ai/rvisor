//! Acceptance tests for Package R2 (`rvisor-kernel-frames` v0).
//!
//! Every required behaviour is exercised against `rvisor-kernel-frames`'s public API.

mod common;

use std::sync::atomic::Ordering;

use rvisor_kernel_core::{DirtyFrames, DirtyRange, ExtentRun, RegionId};
use rvisor_kernel_frames::{
    DirtyPage, ExtentPool, FrameError, GuestAccessError, PAGE_SIZE, PageRange,
};

#[test]
fn r2_extent_allocation_via_host_and_extent_run_conversion() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();
    let allocs_before = host.alloc_calls();
    let releases_before = host.release_calls();

    // Allocate a 4-page anonymous extent strictly through rvisor_kernel_core::Host.
    let slice = pool
        .alloc_extent(4)
        .expect("alloc_extent(4) should succeed");
    assert_eq!(slice.start_page, 0);
    assert_eq!(slice.page_count, 4);
    assert!(host.alloc_calls() > allocs_before);
    assert_eq!(pool.live_frames(), 4);
    assert_eq!(pool.live_regions(), 1);

    // Produce plain rvisor_kernel_core::ExtentRun descriptors for Platform::map
    // (both whole extent and interior subrange).
    let full_run: ExtentRun = pool.extent_run(slice).expect("extent_run on full slice");
    let region_id = full_run.region;
    assert!(host.is_region_live(region_id));
    assert_eq!(full_run.offset, 0);
    assert_eq!(full_run.len, (4 * PAGE_SIZE) as u64);

    let sub = slice.subrange(1, 2).expect("subrange(1, 2)");
    let sub_run: ExtentRun = pool.extent_run(sub).expect("extent_run on subrange");
    assert_eq!(sub_run.region, full_run.region);
    assert_eq!(sub_run.offset, PAGE_SIZE as u64);
    assert_eq!(sub_run.len, (2 * PAGE_SIZE) as u64);

    // Also verify freshly allocated anonymous pages are zero-initialized.
    let mut zeros = [0xFFu8; 64];
    pool.copy_from_guest(slice.extent, 0, &mut zeros).unwrap();
    assert!(zeros.iter().all(|&b| b == 0));

    // Share once: releasing the first holder must NOT release the Host region.
    let shared = pool.share_range(slice).expect("share_range");
    let first_release = pool.release_range(shared).expect("first release");
    assert_eq!(first_release.freed_pages, 0);
    assert!(host.is_region_live(region_id));
    assert_eq!(pool.live_regions(), 1);

    // Releasing the last reference must immediately call Host::release_region.
    let final_release = pool.release_range(slice).expect("final release");
    assert_eq!(final_release.freed_pages, 4);
    assert_eq!(final_release.remaining_live, 0);
    assert!(!host.is_region_live(region_id));
    assert!(host.release_calls() > releases_before);
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);

    // Verify map_readonly_private via Host as well.
    let source_id = 0x50u64;
    let mut source_bytes = vec![0u8; 2 * PAGE_SIZE];
    for (i, b) in source_bytes.iter_mut().enumerate() {
        *b = ((i * 31 + 7) & 0xFF) as u8;
    }
    host.register_readonly_source(source_id, source_bytes.clone());

    let map_ro_before = host.map_ro_calls();
    let ro_slice = pool
        .map_readonly_private(source_id, 0, 2)
        .expect("map_readonly_private");
    assert!(host.map_ro_calls() > map_ro_before);

    let ro_run = pool.extent_run(ro_slice).expect("extent_run on ro slice");
    let ro_region_id = ro_run.region;
    assert!(host.is_region_live(ro_region_id));
    assert_eq!(ro_run.offset, 0);
    assert_eq!(ro_run.len, (2 * PAGE_SIZE) as u64);

    let mut read_back = vec![0u8; 2 * PAGE_SIZE];
    pool.copy_from_guest(ro_slice.extent, 0, &mut read_back)
        .unwrap();
    assert_eq!(read_back, source_bytes);

    // Private CoW write must not mutate the underlying read-only source.
    pool.write_u64(ro_slice.extent, 16, 0xDEAD_BEEF_CAFE_BABEu64)
        .unwrap();
    assert_eq!(
        pool.read_u64(ro_slice.extent, 16).unwrap(),
        0xDEAD_BEEF_CAFE_BABEu64
    );
    assert_eq!(host.readonly_source_bytes(source_id).unwrap(), source_bytes);

    pool.release_range(ro_slice).unwrap();
    assert!(!host.is_region_live(ro_region_id));
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn r2_range_refcount_frees_unmapped_subrange() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();

    // Allocate a 16-page extent and stamp every page with unique deterministic bytes.
    let holder1 = pool.alloc_extent(16).expect("alloc 16 pages");
    let base_run = pool.extent_run(holder1).unwrap();
    let region_id = base_run.region;

    let make_page_pattern = |p: u32| -> Vec<u8> {
        (0..PAGE_SIZE)
            .map(|i| ((p as usize * 37 + i * 13 + 5) & 0xFF) as u8)
            .collect()
    };

    for p in 0..16u32 {
        let pattern = make_page_pattern(p);
        pool.copy_to_guest(holder1.extent, (p as u64) * (PAGE_SIZE as u64), &pattern)
            .unwrap();
    }

    // Share all 16 pages with a second holder.
    let holder2 = pool.share_range(holder1).expect("share 16 pages");
    assert!(pool.is_shared(holder1));
    assert_eq!(pool.page_refcount(holder1.extent, 7), 2);
    assert_eq!(pool.live_frames(), 16);

    // Release 15 of the 16 pages across BOTH holders, keeping only interior page 7 alive.
    let left = holder1.subrange(0, 7).unwrap();
    let survivor = holder1.subrange(7, 1).unwrap();
    let right = holder1.subrange(8, 8).unwrap();

    // First holder drops [0..7) and [8..16): refcount drops 2 -> 1 (nothing freed yet).
    let o1 = pool.release_range(left).unwrap();
    let o2 = pool.release_range(right).unwrap();
    assert_eq!(o1.freed_pages, 0);
    assert_eq!(o2.freed_pages, 0);
    assert_eq!(pool.live_frames(), 16);

    // Second holder drops [0..7) and [8..16): refcount drops 1 -> 0 -> 15 pages reclaimed immediately!
    let o3 = pool.release_range(holder2.subrange(0, 7).unwrap()).unwrap();
    let o4 = pool.release_range(holder2.subrange(8, 8).unwrap()).unwrap();
    assert_eq!(o3.freed_pages, 7);
    assert_eq!(o3.freed_ranges.as_slice(), &[PageRange::new(0, 7)]);
    assert_eq!(o4.freed_pages, 8);
    assert_eq!(o4.freed_ranges.as_slice(), &[PageRange::new(8, 8)]);

    // Also drop holder2's reference to page 7 so only 1 single reference on 1 page remains.
    let o5 = pool.release_range(holder2.subrange(7, 1).unwrap()).unwrap();
    assert_eq!(o5.freed_pages, 0);

    // Verify accounting: 1 live frame, 15 reclaimed free frames ready for reuse.
    let stats = pool.stats();
    assert_eq!(stats.live_frames, 1);
    assert_eq!(stats.reclaimed_free_frames, 15);
    assert_eq!(pool.extent_live_pages(holder1.extent), 1);
    assert!(!pool.is_shared(survivor));
    assert_eq!(pool.page_refcount(holder1.extent, 7), 1);

    // Every one of the 15 unmapped pages is non-resident and returns WouldFault.
    for p in (0..7u32).chain(8..16u32) {
        assert_eq!(pool.page_refcount(holder1.extent, p), 0);
        assert!(!pool.is_resident(holder1.subrange(p, 1).unwrap()));
        assert_eq!(
            pool.extent_run(holder1.subrange(p, 1).unwrap()),
            Err(FrameError::NotResident)
        );
        assert_eq!(
            pool.read_u8(holder1.extent, (p as u64) * (PAGE_SIZE as u64)),
            Err(GuestAccessError::WouldFault)
        );
    }

    // Surviving page 7 retains its exact bytes and valid ExtentRun.
    let survivor_run = pool.extent_run(survivor).unwrap();
    assert_eq!(survivor_run.region, base_run.region);
    assert_eq!(survivor_run.offset, (7 * PAGE_SIZE) as u64);
    assert_eq!(survivor_run.len, PAGE_SIZE as u64);

    let mut actual_page7 = vec![0u8; PAGE_SIZE];
    pool.copy_from_guest(survivor.extent, survivor.byte_offset(), &mut actual_page7)
        .unwrap();
    assert_eq!(actual_page7, make_page_pattern(7));

    // Verify reclaimed pages are genuinely reused by subsequent anonymous allocations
    // without allocating a new Host region, and return zero-initialized bytes.
    let allocs_before_reuse = pool.stats().host_allocs;
    let reused = pool.alloc_extent(8).expect("reuse 8 reclaimed pages");
    assert_eq!(pool.stats().host_allocs, allocs_before_reuse);
    assert_eq!(pool.stats().reused_allocs, 1);
    assert_eq!(pool.stats().live_frames, 9);
    assert_eq!(pool.stats().reclaimed_free_frames, 7);

    let mut reused_bytes = vec![0xAAu8; 8 * PAGE_SIZE];
    pool.copy_from_guest(reused.extent, 0, &mut reused_bytes)
        .unwrap();
    assert!(reused_bytes.iter().all(|&b| b == 0));

    // Surviving page 7 is still completely intact.
    pool.copy_from_guest(survivor.extent, survivor.byte_offset(), &mut actual_page7)
        .unwrap();
    assert_eq!(actual_page7, make_page_pattern(7));

    // Release surviving page and reused extent -> Host region released cleanly.
    pool.release_range(survivor).unwrap();
    assert!(host.is_region_live(region_id)); // still held by `reused`
    pool.release_range(reused).unwrap();
    assert!(!host.is_region_live(region_id));
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);

    // Also exercise the 16 MiB (4096-page) shared -> unmap 4095 pages case.
    let big1 = pool.alloc_extent(4096).expect("alloc 16 MiB");
    let big_run = pool.extent_run(big1).unwrap();
    let big_rid = big_run.region;
    let sentinel = 0x1122_3344_5566_7788u64;
    pool.write_u64(big1.extent, 2048 * (PAGE_SIZE as u64) + 64, sentinel)
        .unwrap();
    let big2 = pool.share_range(big1).unwrap();

    pool.release_range(big1.subrange(0, 2048).unwrap()).unwrap();
    pool.release_range(big1.subrange(2049, 2047).unwrap())
        .unwrap();
    pool.release_range(big2.subrange(0, 2048).unwrap()).unwrap();
    pool.release_range(big2.subrange(2049, 2047).unwrap())
        .unwrap();

    assert_eq!(pool.live_frames(), 1);
    assert_eq!(pool.stats().reclaimed_free_frames, 4095);
    assert_eq!(
        pool.read_u64(big1.extent, 2048 * (PAGE_SIZE as u64) + 64)
            .unwrap(),
        sentinel
    );

    pool.release_range(big1.subrange(2048, 1).unwrap()).unwrap();
    pool.release_range(big2.subrange(2048, 1).unwrap()).unwrap();
    assert!(!host.is_region_live(big_rid));
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn r2_extent_copy_and_software_dirty_set() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();
    let src = pool.alloc_extent(6).expect("alloc src");
    let dst = pool.alloc_extent(6).expect("alloc dst");

    // Initially no dirty pages.
    assert!(pool.drain_dirty().is_empty());

    // Write into pages 0, 2, and 4 of `src` using different warden write primitives.
    let payload: Vec<u8> = (0..128).map(|i| (i as u8).wrapping_mul(3)).collect();
    pool.copy_to_guest(src.extent, 32, &payload).unwrap(); // src page 0
    pool.store_u64(
        src.extent,
        (2 * PAGE_SIZE + 8) as u64,
        0xCAFE_BABE_1234_5678,
        Ordering::Release,
    )
    .unwrap(); // src page 2
    // Failed CAS on src page 3 must NOT mark page 3 dirty.
    let cas_miss = pool
        .cas_u32(
            src.extent,
            (3 * PAGE_SIZE) as u64,
            999,
            123,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .unwrap();
    assert_eq!(cas_miss, Err(0));
    // Successful CAS on src page 4 MUST mark page 4 dirty.
    let cas_hit = pool
        .cas_u32(
            src.extent,
            (4 * PAGE_SIZE) as u64,
            0,
            0x7788_99AA,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .unwrap();
    assert_eq!(cas_hit, Ok(0));

    let src_p0 = pool.dirty_page_for(src.extent, 0).unwrap();
    let src_p1 = pool.dirty_page_for(src.extent, 1).unwrap();
    let src_p2 = pool.dirty_page_for(src.extent, 2).unwrap();
    let src_p3 = pool.dirty_page_for(src.extent, 3).unwrap();
    let src_p4 = pool.dirty_page_for(src.extent, 4).unwrap();
    let src_p5 = pool.dirty_page_for(src.extent, 5).unwrap();

    // Drain pass 1: exactly src pages {0, 2, 4} must be recorded, and NO untouched pages.
    let pass1 = pool.drain_dirty();
    assert_eq!(pass1.len(), 3);
    assert!(pass1.contains(src_p0));
    assert!(!pass1.contains(src_p1));
    assert!(pass1.contains(src_p2));
    assert!(!pass1.contains(src_p3));
    assert!(pass1.contains(src_p4));
    assert!(!pass1.contains(src_p5));

    // Immediate second drain must be completely empty.
    assert!(pool.drain_dirty().is_empty());

    // Copy PAGE_SIZE + 2049 bytes from src (starting at offset 0) into dst starting at page 1 + 2048
    // so the destination range [6144, 12289) spans dst pages 1, 2, and byte 0 of page 3
    // (leaving dst pages 0, 4, 5 untouched).
    let copy_len = PAGE_SIZE + 2049;
    pool.copy_extent(
        src.extent,
        0,
        dst.extent,
        (PAGE_SIZE + 2048) as u64,
        copy_len,
    )
    .unwrap();

    // Verify bytes copied into dst match src byte-for-byte.
    let mut src_check = vec![0u8; copy_len];
    let mut dst_check = vec![0u8; copy_len];
    pool.copy_from_guest(src.extent, 0, &mut src_check).unwrap();
    pool.copy_from_guest(dst.extent, (PAGE_SIZE + 2048) as u64, &mut dst_check)
        .unwrap();
    assert_eq!(src_check, dst_check);
    assert_eq!(&dst_check[32..32 + payload.len()], payload.as_slice());

    // Drain pass 2: only dst pages {1, 2, 3} are dirty; src pages and untouched dst pages are clean.
    let dst_p0 = pool.dirty_page_for(dst.extent, 0).unwrap();
    let dst_p1 = pool.dirty_page_for(dst.extent, 1).unwrap();
    let dst_p2 = pool.dirty_page_for(dst.extent, 2).unwrap();
    let dst_p3 = pool.dirty_page_for(dst.extent, 3).unwrap();
    let dst_p4 = pool.dirty_page_for(dst.extent, 4).unwrap();
    let dst_p5 = pool.dirty_page_for(dst.extent, 5).unwrap();

    // Merge with a simulated Platform::take_dirty() log reporting an extra platform-dirtied page.
    let platform_dirty = DirtyFrames {
        ranges: vec![
            DirtyRange {
                region: dst_p1.region,
                page_offset: dst_p1.page as u64, // overlaps software dirty -> must deduplicate cleanly
                page_count: 1,
            },
            DirtyRange {
                region: dst_p5.region,
                page_offset: dst_p5.page as u64, // platform-only dirty page
                page_count: 1,
            },
        ],
    };
    let mut pass2 = pool.drain_dirty_with_platform(Some(&platform_dirty));

    // Also test merging a Host::dirty_pages bitmap format.
    let host_bitmap = [1u64 << 0]; // marks RegionId(999), page 10
    pass2.merge_host_bitmap(RegionId(999), 10, 64, &host_bitmap);

    assert_eq!(pass2.len(), 5);
    assert!(pass2.contains(dst_p1));
    assert!(pass2.contains(dst_p2));
    assert!(pass2.contains(dst_p3));
    assert!(pass2.contains(dst_p5));
    assert!(pass2.contains(DirtyPage::new(RegionId(999), 10)));
    assert!(!pass2.contains(dst_p0));
    assert!(!pass2.contains(dst_p4));
    assert!(!pass2.contains(src_p0));

    // Draining again must be clean for the next pass.
    assert!(pool.drain_dirty().is_empty());

    pool.release_range(src).unwrap();
    pool.release_range(dst).unwrap();
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn r2_nonfaulting_load_store_cas_and_bulk_copy() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();
    let ext = pool.alloc_extent(4).expect("alloc 4 pages");

    // 1. Single-fetch volatile/atomic u8 / u16 / u32 / u64 reads and writes
    //    (aligned, unaligned, and straddling a 4 KiB page boundary).
    pool.write_u8(ext.extent, 3, 0xAB).unwrap();
    assert_eq!(pool.read_u8(ext.extent, 3).unwrap(), 0xAB);

    pool.write_u16(ext.extent, 5, 0xBEEF).unwrap(); // unaligned u16
    assert_eq!(pool.read_u16(ext.extent, 5).unwrap(), 0xBEEF);

    pool.write_u32(ext.extent, 4094, 0x1234_5678).unwrap(); // crosses page 0 -> page 1!
    assert_eq!(pool.read_u32(ext.extent, 4094).unwrap(), 0x1234_5678);

    pool.write_u64(ext.extent, 8189, 0x0123_4567_89AB_CDEF)
        .unwrap(); // crosses page 1 -> page 2!
    assert_eq!(
        pool.read_u64(ext.extent, 8189).unwrap(),
        0x0123_4567_89AB_CDEF
    );

    // Cross-page write at 8189..8197 must have dirtied both page 1 and page 2.
    let dirty = pool.drain_dirty();
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 0).unwrap()));
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 1).unwrap()));
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 2).unwrap()));
    assert!(!dirty.contains(pool.dirty_page_for(ext.extent, 3).unwrap()));

    // 2. Aligned atomic load/store and CAS (u32 and u64).
    let off32 = (3 * PAGE_SIZE + 16) as u64;
    let off64 = (3 * PAGE_SIZE + 32) as u64;

    pool.store_u32(ext.extent, off32, 42, Ordering::Release)
        .unwrap();
    assert_eq!(
        pool.load_u32(ext.extent, off32, Ordering::Acquire).unwrap(),
        42
    );

    // Mismatching CAS returns Ok(Err(actual)) without changing memory.
    assert_eq!(
        pool.cas_u32(
            ext.extent,
            off32,
            99,
            100,
            Ordering::AcqRel,
            Ordering::Acquire
        )
        .unwrap(),
        Err(42)
    );
    assert_eq!(
        pool.load_u32(ext.extent, off32, Ordering::Acquire).unwrap(),
        42
    );

    // Matching CAS returns Ok(Ok(prev)) and updates memory.
    assert_eq!(
        pool.cas_u32(
            ext.extent,
            off32,
            42,
            100,
            Ordering::AcqRel,
            Ordering::Acquire
        )
        .unwrap(),
        Ok(42)
    );
    assert_eq!(
        pool.load_u32(ext.extent, off32, Ordering::Acquire).unwrap(),
        100
    );

    pool.store_u64(ext.extent, off64, 0xAAAA_BBBB_CCCC_DDDD, Ordering::Release)
        .unwrap();
    assert_eq!(
        pool.load_u64(ext.extent, off64, Ordering::Acquire).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD
    );
    assert_eq!(
        pool.cas_u64(
            ext.extent,
            off64,
            0x0000_0000_0000_0000,
            0x1111_2222_3333_4444,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .unwrap(),
        Err(0xAAAA_BBBB_CCCC_DDDD)
    );
    assert_eq!(
        pool.cas_u64(
            ext.extent,
            off64,
            0xAAAA_BBBB_CCCC_DDDD,
            0x1111_2222_3333_4444,
            Ordering::AcqRel,
            Ordering::Acquire,
        )
        .unwrap(),
        Ok(0xAAAA_BBBB_CCCC_DDDD)
    );
    assert_eq!(
        pool.load_u64(ext.extent, off64, Ordering::Acquire).unwrap(),
        0x1111_2222_3333_4444
    );

    // Misaligned atomic operations must be rejected with GuestAccessError::Misaligned.
    assert_eq!(
        pool.load_u32(ext.extent, off32 + 2, Ordering::Acquire),
        Err(GuestAccessError::Misaligned)
    );
    assert_eq!(
        pool.store_u32(ext.extent, off32 + 1, 1, Ordering::Release),
        Err(GuestAccessError::Misaligned)
    );
    assert_eq!(
        pool.cas_u32(
            ext.extent,
            off32 + 3,
            0,
            1,
            Ordering::AcqRel,
            Ordering::Acquire
        ),
        Err(GuestAccessError::Misaligned)
    );
    assert_eq!(
        pool.load_u64(ext.extent, off64 + 4, Ordering::Acquire),
        Err(GuestAccessError::Misaligned)
    );
    assert_eq!(
        pool.store_u64(ext.extent, off64 + 4, 1, Ordering::Release),
        Err(GuestAccessError::Misaligned)
    );
    assert_eq!(
        pool.cas_u64(
            ext.extent,
            off64 + 4,
            0,
            1,
            Ordering::AcqRel,
            Ordering::Acquire
        ),
        Err(GuestAccessError::Misaligned)
    );

    // 3. Out-of-line bulk copy across unaligned offsets and multiple pages.
    let bulk_in: Vec<u8> = (0..9001).map(|i| ((i * 29 + 11) & 0xFF) as u8).collect();
    let bulk_off = 13u64;
    pool.copy_to_guest(ext.extent, bulk_off, &bulk_in).unwrap();
    let mut bulk_out = vec![0u8; bulk_in.len()];
    pool.copy_from_guest(ext.extent, bulk_off, &mut bulk_out)
        .unwrap();
    assert_eq!(bulk_out, bulk_in);

    // Drain dirty set before testing non-resident WouldFault atomicity.
    let _ = pool.drain_dirty();

    // 4. Release interior page 1 so [0..1) and [2..4) are resident while page 1 is non-resident.
    pool.release_range(ext.subrange(1, 1).unwrap()).unwrap();
    let nonres_off = PAGE_SIZE as u64;

    assert_eq!(
        pool.read_u8(ext.extent, nonres_off),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.write_u64(ext.extent, nonres_off, 1),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.load_u32(ext.extent, nonres_off, Ordering::Acquire),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.store_u64(ext.extent, nonres_off, 1, Ordering::Release),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.cas_u32(
            ext.extent,
            nonres_off,
            0,
            1,
            Ordering::AcqRel,
            Ordering::Acquire
        ),
        Err(GuestAccessError::WouldFault)
    );
    let mut tmp = [0u8; 16];
    assert_eq!(
        pool.copy_from_guest(ext.extent, nonres_off, &mut tmp),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.copy_to_guest(ext.extent, nonres_off, &tmp),
        Err(GuestAccessError::WouldFault)
    );

    // Access spanning resident page 0 into non-resident page 1 must fail atomically
    // with WouldFault, leaving page 0 bytes and dirty set completely untouched!
    let before_byte = pool.read_u8(ext.extent, (PAGE_SIZE - 4) as u64).unwrap();
    assert_eq!(
        pool.copy_to_guest(ext.extent, (PAGE_SIZE - 4) as u64, &[0xFF; 8]),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.read_u8(ext.extent, (PAGE_SIZE - 4) as u64).unwrap(),
        before_byte
    );
    assert!(pool.drain_dirty().is_empty());

    // Out-of-bounds and overflow offsets return WouldFault.
    assert_eq!(
        pool.read_u8(ext.extent, (4 * PAGE_SIZE) as u64),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(
        pool.copy_from_guest(ext.extent, u64::MAX - 2, &mut tmp),
        Err(GuestAccessError::WouldFault)
    );

    // Clean up remaining resident pages and verify stale ExtentId returns WouldFault.
    pool.release_range(ext.subrange(0, 1).unwrap()).unwrap();
    pool.release_range(ext.subrange(2, 2).unwrap()).unwrap();
    assert_eq!(
        pool.read_u8(ext.extent, 0),
        Err(GuestAccessError::WouldFault)
    );
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn r2_no_leaked_extents_after_teardown() {
    let host = common::mock_host();
    // Take exclusive guard so global `host.live_region_count() == 0` is deterministic
    // even when cargo runs integration tests in parallel.
    let _exclusive = host.exclusive_guard();
    assert_eq!(host.live_region_count(), 0);

    {
        let pool = ExtentPool::new();
        let mut live_slices = Vec::new();

        // Allocate a mix of single-page and multi-page extents.
        for &pages in &[1u32, 1, 2, 4, 8, 16, 64, 128] {
            let s = pool.alloc_extent(pages).expect("alloc mix");
            pool.write_u64(s.extent, 0, pages as u64).unwrap();
            live_slices.push(s);
        }

        // Split, share, partially unmap, and trigger reclaimed-range reuse.
        let big = live_slices.pop().unwrap(); // 128 pages
        let big_shared = pool.share_range(big).unwrap();
        let (big_left, big_right) = big.split_at(96).unwrap();
        pool.release_range(big_left).unwrap();
        pool.release_range(big_shared.subrange(0, 96).unwrap())
            .unwrap();
        // 96 pages reclaimed! Allocate 32 + 64 pages reusing them.
        let r1 = pool.alloc_extent(32).unwrap();
        let r2 = pool.alloc_extent(64).unwrap();
        assert!(pool.stats().reused_allocs >= 2);

        // Duplicate via CoW helper and copy between extents.
        let dup = pool.duplicate_slice(big_right).unwrap();
        pool.copy_extent(dup.extent, 0, r1.extent, 0, 4 * PAGE_SIZE)
            .unwrap();

        // Also map a read-only private extent.
        let ro_id = 0x7777u64;
        host.register_readonly_source(ro_id, vec![0x5Au8; 4 * PAGE_SIZE]);
        let ro = pool.map_readonly_private(ro_id, 0, 4).unwrap();

        // Release everything explicitly.
        pool.release_range(big_right).unwrap();
        pool.release_range(big_shared.subrange(96, 32).unwrap())
            .unwrap();
        pool.release_range(r1).unwrap();
        pool.release_range(r2).unwrap();
        pool.release_range(dup).unwrap();
        pool.release_range(ro).unwrap();
        for s in live_slices {
            pool.release_range(s).unwrap();
        }

        let stats = pool.stats();
        assert_eq!(stats.live_frames, 0);
        assert_eq!(stats.reclaimed_free_frames, 0);
        assert_eq!(stats.live_extents, 0);
        assert_eq!(stats.live_regions, 0);
        assert_eq!(
            stats.host_allocs + stats.host_readonly_maps,
            stats.host_releases
        );
        assert_eq!(host.live_region_count(), 0);
    }

    // Also verify Drop teardown of a non-empty ExtentPool leaks zero Host regions.
    {
        let pool = ExtentPool::new();
        let _a = pool.alloc_extent(4).unwrap();
        let _b = pool.alloc_extent(16).unwrap();
        assert_eq!(pool.live_regions(), 2);
        assert_eq!(host.live_region_count(), 2);
    }
    assert_eq!(host.live_region_count(), 0);
}
