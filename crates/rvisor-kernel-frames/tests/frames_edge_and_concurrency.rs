//! Concurrency, partial-release, overlap, error-handling, and dirty-tracking
//! edge-case tests for `rvisor-kernel-frames`.

mod common;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use rvisor_kernel_core::{HostError, HostRegion, RegionId};
use rvisor_kernel_frames::{DirtyPageSet, ExtentPool, FrameError, GuestAccessError, PAGE_SIZE};

#[test]
fn concurrent_cas_increments_and_vcpu_mutation_are_race_free() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let ext = pool.alloc_extent(4).unwrap();

    let threads = 8usize;
    let iters_per_thread = 5_000u32;
    let barrier = Arc::new(Barrier::new(threads));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let pool = Arc::clone(&pool);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for i in 0..iters_per_thread {
                // Contended CAS increment on u32 at offset 0 (page 0).
                loop {
                    let cur = pool.load_u32(ext.extent, 0, Ordering::Acquire).unwrap();
                    if pool
                        .cas_u32(
                            ext.extent,
                            0,
                            cur,
                            cur + 1,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .unwrap()
                        .is_ok()
                    {
                        break;
                    }
                }

                // Contended CAS increment on u64 at page 1 offset 8.
                let off64 = (PAGE_SIZE + 8) as u64;
                loop {
                    let cur = pool.load_u64(ext.extent, off64, Ordering::Acquire).unwrap();
                    if pool
                        .cas_u64(
                            ext.extent,
                            off64,
                            cur,
                            cur + 1,
                            Ordering::AcqRel,
                            Ordering::Acquire,
                        )
                        .unwrap()
                        .is_ok()
                    {
                        break;
                    }
                }

                // Concurrent bulk copy + reads on page 2 (simulating concurrent guest vCPU writes).
                let slot_off = (2 * PAGE_SIZE + (tid * 32)) as u64;
                let buf = [(i & 0xFF) as u8; 32];
                pool.copy_to_guest(ext.extent, slot_off, &buf).unwrap();
                let mut read_back = [0u8; 32];
                pool.copy_from_guest(ext.extent, slot_off, &mut read_back)
                    .unwrap();
                assert_eq!(read_back, buf);
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let expected = (threads as u32) * iters_per_thread;
    assert_eq!(
        pool.load_u32(ext.extent, 0, Ordering::SeqCst).unwrap(),
        expected
    );
    assert_eq!(
        pool.load_u64(ext.extent, (PAGE_SIZE + 8) as u64, Ordering::SeqCst)
            .unwrap(),
        expected as u64
    );

    // Pages 0, 1, 2 were written; page 3 was never written!
    let dirty = pool.drain_dirty();
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 0).unwrap()));
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 1).unwrap()));
    assert!(dirty.contains(pool.dirty_page_for(ext.extent, 2).unwrap()));
    assert!(!dirty.contains(pool.dirty_page_for(ext.extent, 3).unwrap()));

    pool.release_range(ext).unwrap();
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn concurrent_writes_and_drain_dirty_lose_zero_dirty_pages() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let total_pages = 256u32;
    let ext = pool.alloc_extent(total_pages).unwrap();

    let mut expected_dirty = DirtyPageSet::new();
    for p in 0..total_pages {
        expected_dirty.insert(pool.dirty_page_for(ext.extent, p).unwrap());
    }

    let done = Arc::new(AtomicBool::new(false));
    let pool_drain = Arc::clone(&pool);
    let done_drain = Arc::clone(&done);
    let drainer = thread::spawn(move || {
        let mut collected = DirtyPageSet::new();
        while !done_drain.load(Ordering::Acquire) {
            let batch = pool_drain.drain_dirty();
            collected.merge(&batch);
        }
        // Final drain after all writers have finished.
        let tail = pool_drain.drain_dirty();
        collected.merge(&tail);
        collected
    });

    let writer_threads = 8u32;
    let pages_per_writer = total_pages / writer_threads;
    let mut writers = Vec::new();
    for t in 0..writer_threads {
        let pool = Arc::clone(&pool);
        writers.push(thread::spawn(move || {
            let start = t * pages_per_writer;
            let end = start + pages_per_writer;
            for round in 0..10u64 {
                for p in start..end {
                    let off = (p as u64) * (PAGE_SIZE as u64) + (round * 8);
                    pool.write_u64(ext.extent, off, round ^ (p as u64)).unwrap();
                }
            }
        }));
    }

    for w in writers {
        w.join().unwrap();
    }
    done.store(true, Ordering::Release);
    let observed = drainer.join().unwrap();

    assert_eq!(observed, expected_dirty);
    assert!(pool.drain_dirty().is_empty());

    pool.release_range(ext).unwrap();
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn concurrent_access_vs_release_never_panics_or_corrupts() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());

    for _round in 0..64 {
        let ext = pool.alloc_extent(4).unwrap();
        pool.write_u64(ext.extent, 0, 0xABCD_1234_5678_90EF)
            .unwrap();
        let barrier = Arc::new(Barrier::new(3));

        let p1 = Arc::clone(&pool);
        let b1 = Arc::clone(&barrier);
        let reader = thread::spawn(move || {
            b1.wait();
            let mut buf = [0u8; 4096];
            for _ in 0..200 {
                match p1.copy_from_guest(ext.extent, 0, &mut buf) {
                    Ok(()) => {}
                    Err(GuestAccessError::WouldFault) => break,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
        });

        let p2 = Arc::clone(&pool);
        let b2 = Arc::clone(&barrier);
        let cas_worker = thread::spawn(move || {
            b2.wait();
            for _ in 0..200 {
                match p2.cas_u64(
                    ext.extent,
                    0,
                    0xABCD_1234_5678_90EF,
                    0xABCD_1234_5678_90EF,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => {}
                    Err(GuestAccessError::WouldFault) => break,
                    Err(other) => panic!("unexpected error: {other}"),
                }
            }
        });

        barrier.wait();
        pool.release_range(ext).unwrap();

        reader.join().unwrap();
        cas_worker.join().unwrap();
    }

    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
}

#[test]
fn multithreaded_alloc_share_partial_unmap_reuse_and_teardown() {
    let host = common::mock_host();
    let _exclusive = host.exclusive_guard();
    assert_eq!(host.live_region_count(), 0);

    let pool = Arc::new(ExtentPool::new());
    let threads = 12usize;
    let barrier = Arc::new(Barrier::new(threads));

    let mut handles = Vec::new();
    for tid in 0..threads {
        let pool = Arc::clone(&pool);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            barrier.wait();
            for iter in 0..100u32 {
                let pages = ((tid as u32 + iter) % 16) + 2;
                let s1 = pool.alloc_extent(pages).unwrap();
                let s2 = pool.share_range(s1).unwrap();
                pool.write_u64(s1.extent, 0, ((tid as u64) << 32) | (iter as u64))
                    .unwrap();

                // Partial unmap prefix across both holders.
                let cut = pages / 2;
                pool.release_range(s1.subrange(0, cut).unwrap()).unwrap();
                pool.release_range(s2.subrange(0, cut).unwrap()).unwrap();

                // Allocate a small extent that can reuse reclaimed space.
                let extra = pool.alloc_extent(1).unwrap();
                pool.copy_extent(
                    s1.extent,
                    (cut as u64) * (PAGE_SIZE as u64),
                    extra.extent,
                    0,
                    PAGE_SIZE,
                )
                .unwrap();

                // Release remaining pages.
                pool.release_range(extra).unwrap();
                pool.release_range(s1.subrange(cut, pages - cut).unwrap())
                    .unwrap();
                pool.release_range(s2.subrange(cut, pages - cut).unwrap())
                    .unwrap();
            }
        }));
    }

    for h in handles {
        h.join().unwrap();
    }

    let stats = pool.stats();
    assert_eq!(stats.live_frames, 0);
    assert_eq!(stats.reclaimed_free_frames, 0);
    assert_eq!(stats.live_extents, 0);
    assert_eq!(stats.live_regions, 0);
    assert_eq!(host.live_region_count(), 0);
}

#[test]
fn overlapping_intra_extent_copy_matches_memmove_across_all_alignments() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();
    let ext = pool.alloc_extent(3).unwrap();
    let total = 3 * PAGE_SIZE;

    let seed_data: Vec<u8> = (0..total).map(|i| ((i * 73 + 19) & 0xFF) as u8).collect();

    // Test every combination of src % 8 and dst % 8, both forward overlap and backward overlap.
    let cases = [
        // (src_off, dst_off, len)
        (0usize, 0usize, 500usize),         // identical
        (16, 24, 4100),                     // backward overlap, same mod 8
        (24, 16, 4100),                     // forward overlap, same mod 8
        (17, 25, 4101),                     // backward overlap, same mod 8 (unaligned)
        (25, 17, 4101),                     // forward overlap, same mod 8 (unaligned)
        (17, 22, 4103),                     // backward overlap, different mod 8
        (22, 17, 4103),                     // forward overlap, different mod 8
        (4090, 4093, 64),                   // short cross-page backward overlap
        (4093, 4090, 64),                   // short cross-page forward overlap
        (0, PAGE_SIZE + 5, PAGE_SIZE + 17), // multi-page overlap
    ];

    for (src_off, dst_off, len) in cases {
        let mut expected = seed_data.clone();
        pool.copy_to_guest(ext.extent, 0, &seed_data).unwrap();
        let _ = pool.drain_dirty();

        expected.copy_within(src_off..src_off + len, dst_off);
        pool.copy_extent(ext.extent, src_off as u64, ext.extent, dst_off as u64, len)
            .unwrap();

        let mut actual = vec![0u8; total];
        pool.copy_from_guest(ext.extent, 0, &mut actual).unwrap();
        assert_eq!(
            actual, expected,
            "overlap copy mismatch for src={src_off}, dst={dst_off}, len={len}"
        );

        // Verify dirty pages match exact destination pages [dst_start_page..=dst_last_page].
        let dirty = pool.drain_dirty();
        let first_p = (dst_off / PAGE_SIZE) as u32;
        let last_p = ((dst_off + len - 1) / PAGE_SIZE) as u32;
        for p in 0..3u32 {
            let dp = pool.dirty_page_for(ext.extent, p).unwrap();
            assert_eq!(
                dirty.contains(dp),
                p >= first_p && p <= last_p,
                "dirty mismatch on page {p} for dst={dst_off}, len={len}"
            );
        }
    }

    // Zero-length copy_extent must succeed and dirty zero pages.
    let _ = pool.drain_dirty();
    pool.copy_extent(ext.extent, 0, ext.extent, 0, 0).unwrap();
    assert!(pool.drain_dirty().is_empty());

    pool.release_range(ext).unwrap();
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn dirty_pages_survive_region_release_before_drain() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::new();
    let ext = pool.alloc_extent(2).unwrap();
    let dp1 = pool.dirty_page_for(ext.extent, 1).unwrap();

    pool.write_u32(ext.extent, PAGE_SIZE as u64 + 12, 0xDEAD_BEEF)
        .unwrap();
    assert!(pool.is_page_dirty(ext.extent, 1));
    assert!(!pool.is_page_dirty(ext.extent, 0));

    // Release the entire extent (and backing region) BEFORE draining dirty pages.
    pool.release_range(ext).unwrap();
    assert_eq!(pool.live_regions(), 0);

    let drained = pool.drain_dirty();
    assert_eq!(drained.len(), 1);
    assert!(drained.contains(dp1));
    assert!(pool.drain_dirty().is_empty());
}

#[test]
fn error_handling_zero_length_oom_and_invalid_host_region() {
    let host = common::mock_host();
    let _exclusive = host.exclusive_guard();
    assert_eq!(host.live_region_count(), 0);

    let pool = ExtentPool::new();

    // Zero-length allocations rejected cleanly.
    assert_eq!(pool.alloc_extent(0), Err(FrameError::InvalidLength));
    assert_eq!(
        pool.map_readonly_private(1, 0, 0),
        Err(FrameError::InvalidLength)
    );

    // Host OOM propagates cleanly with zero leaked state.
    host.set_next_alloc_error(Some(HostError::OutOfMemory));
    assert_eq!(
        pool.alloc_extent(4),
        Err(FrameError::Host(HostError::OutOfMemory))
    );
    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);

    // Invalid HostRegion (misaligned or null base) rejected cleanly.
    host.set_next_bad_region(Some(HostRegion {
        id: RegionId(999_999),
        base: 0,
        len: PAGE_SIZE,
    }));
    assert_eq!(pool.alloc_extent(1), Err(FrameError::InvalidHostRegion));

    host.set_next_bad_region(Some(HostRegion {
        id: RegionId(999_998),
        base: 0x1003, // not 8-byte aligned
        len: PAGE_SIZE,
    }));
    assert_eq!(pool.alloc_extent(1), Err(FrameError::InvalidHostRegion));

    assert_eq!(pool.live_frames(), 0);
    assert_eq!(pool.live_regions(), 0);
    assert_eq!(host.live_region_count(), 0);
}

#[test]
fn reuse_straddling_never_used_tail_reads_zero() {
    let host = common::mock_host();
    let _guard = host.shared_guard();

    let pool = ExtentPool::with_min_slab_pages(8);
    let keep = pool.alloc_extent(1).unwrap();
    let used = pool.alloc_extent(2).unwrap();
    pool.copy_to_guest(used.extent, 0, &[0xFF; 2 * PAGE_SIZE])
        .unwrap();
    pool.release_range(used).unwrap();

    // Carves [1, 5): two previously used pages plus two never handed out.
    let reused = pool.alloc_extent(4).unwrap();
    assert_eq!(pool.stats().host_allocs, 1);
    let mut bytes = vec![0xAAu8; 4 * PAGE_SIZE];
    pool.copy_from_guest(reused.extent, 0, &mut bytes).unwrap();
    assert!(bytes.iter().all(|&b| b == 0));

    pool.release_range(reused).unwrap();
    pool.release_range(keep).unwrap();
    assert_eq!(pool.live_regions(), 0);
}
