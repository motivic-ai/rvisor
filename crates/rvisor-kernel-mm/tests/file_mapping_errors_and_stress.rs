#![forbid(unsafe_code)]

//! Package F3 concurrency stress, `MAP_FIXED`/backing/rmap error handling, and refused
//! `munmap`/`mprotect` frame-retention integration tests.

mod common;
mod file_mapping_common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_core::{Access, PlatformError, Prot};
use rvisor_kernel_frames::{ExtentId, ExtentPool, ExtentSlice, PAGE_SIZE};
use rvisor_kernel_mm::{FaultError, FileBacking, MmError, MmManager, PageInExtent, PageInOutcome};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use common::{MockPlatform, mock_host};
use file_mapping_common::{
    HookPlatform, PAGE_U64, TestLazyBacking, assert_space_refuses, one_page_fault_mm,
};

#[test]
fn f3_concurrent_stress_mmap_munmap_fork_fault_write_and_truncate() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    // Shared FileContents exercised concurrently by all worker threads.
    let fc_a = mm
        .create_file_content_from_bytes(&main_thread, &[0x11u8; 8 * PAGE_SIZE])
        .unwrap();
    let fc_b = mm
        .create_file_content_from_bytes(&main_thread, &[0x22u8; 8 * PAGE_SIZE])
        .unwrap();

    // Shared long-lived address spaces mapped to fc_a & fc_b.
    let as_shared_1 = mm.create_address_space(&main_thread).unwrap();
    let as_shared_2 = mm.create_address_space(&main_thread).unwrap();
    let fixed_va_a = 0x0000_0000_4000_0000u64;
    let fixed_va_b = 0x0000_0000_4100_0000u64;

    mm.mmap_file(
        &main_thread,
        as_shared_1,
        fixed_va_a,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc_a,
        0,
    )
    .unwrap();
    mm.mmap_file(
        &main_thread,
        as_shared_2,
        fixed_va_a,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc_a,
        0,
    )
    .unwrap();
    mm.mmap_file(
        &main_thread,
        as_shared_2,
        fixed_va_b,
        8 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_PRIVATE | MAP_FIXED,
        fc_b,
        0,
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let barrier = Arc::new(Barrier::new(6));
    let mut handles = Vec::new();

    // Worker 1 & 2: Concurrent mmap_file / mprotect / partial munmap / fault / destroy_address_space.
    for tid in 0..2u64 {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = mm.quiescence().register();
            barrier.wait();
            for iter in 0..120u64 {
                let as_local = mm.create_address_space(&t).unwrap();
                let fc = if (iter + tid).is_multiple_of(2) {
                    fc_a
                } else {
                    fc_b
                };
                let flags = if iter.is_multiple_of(3) {
                    MAP_PRIVATE
                } else {
                    MAP_SHARED
                };
                let va = mm
                    .mmap_file(
                        &t,
                        as_local,
                        0,
                        4 * PAGE_U64,
                        Prot::READ.union(Prot::WRITE),
                        flags,
                        fc,
                        (iter % 4) * PAGE_U64,
                    )
                    .unwrap();
                // Fault, read, write (may hit SIGBUS when concurrent truncator shrinks file!).
                let _ = mm.handle_fault(as_local, va, Access::UNKNOWN);
                let _ = mm.handle_fault(as_local, va, Access::UNKNOWN);
                let _ = mm.write_guest_u64(as_local, va + PAGE_U64, iter);
                let _ = mm.mprotect(&t, as_local, va + PAGE_U64, PAGE_U64, Prot::READ);
                let _ = mm.munmap(&t, as_local, va + PAGE_U64, PAGE_U64);
                // MAP_FIXED overwrite on remaining range.
                let _ = mm.mmap_file(
                    &t,
                    as_local,
                    va,
                    2 * PAGE_U64,
                    Prot::READ.union(Prot::WRITE),
                    MAP_SHARED | MAP_FIXED,
                    fc_b,
                    0,
                );
                let _ = mm.read_guest_u64(as_local, va);
                mm.destroy_address_space(&t, as_local).unwrap();
            }
        }));
    }

    // Worker 3: Concurrent fault + copy_in + copy_out on shared address spaces.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let page = (i % 8) * PAGE_U64;
                let access = match i % 3 {
                    0 => Access::READ,
                    1 => Access::WRITE,
                    _ => Access::UNKNOWN,
                };
                let _ = mm.handle_fault(as_shared_1, fixed_va_a + page, access);
                let _ = mm.handle_fault(as_shared_2, fixed_va_a + page, access);
                let _ = mm.handle_fault(as_shared_2, fixed_va_b + page, access);
                let _ = mm.write_guest_u64(as_shared_1, fixed_va_a + page, i);
                let _ = mm.read_guest_u64(as_shared_2, fixed_va_a + page);
                let _ = mm.write_guest_u64(as_shared_2, fixed_va_b + page, i ^ 0xFF);
                i += 1;
            }
        }));
    }

    // Worker 4: Concurrent fork_cow on live address space + child faults + teardown.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let t = mm.quiescence().register();
            barrier.wait();
            for iter in 0..80u64 {
                let child = mm.fork_cow(&t, as_shared_2).unwrap();
                let p = (iter % 8) * PAGE_U64;
                let _ = mm.handle_fault(child, fixed_va_a + p, Access::UNKNOWN);
                let _ = mm.write_guest_u64(child, fixed_va_b + p, iter + 1);
                let _ = mm.read_guest_u64(child, fixed_va_a + p);
                mm.destroy_address_space(&t, child).unwrap();
            }
        }));
    }

    // Worker 5: Concurrent write_file + write_protect_file_content + write_protect_address_space.
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut i = 0u64;
            while !stop.load(Ordering::Relaxed) {
                let off = (i % 7) * PAGE_U64 + (i % 64) * 8;
                let _ = mm.write_file(fc_a, off, &i.to_le_bytes());
                let _ = mm.write_file(fc_b, off, &(i.wrapping_mul(3)).to_le_bytes());
                if i.is_multiple_of(5) {
                    let _ = mm.write_protect_file_content(fc_a);
                }
                if i.is_multiple_of(7) {
                    let _ = mm.write_protect_address_space(as_shared_2);
                }
                i += 1;
            }
        }));
    }

    // Worker 6: Concurrent truncate_file (shrinking mid-page, to 0, and regrowing!).
    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        let stop = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let sizes = [
                8 * PAGE_U64,
                5 * PAGE_U64 + 777,
                2 * PAGE_U64,
                0,
                3 * PAGE_U64 + 123,
                8 * PAGE_U64,
            ];
            let mut idx = 0usize;
            while !stop.load(Ordering::Relaxed) {
                let sz = sizes[idx % sizes.len()];
                mm.truncate_file(fc_a, sz).unwrap();
                mm.truncate_file(fc_b, sizes[(idx + 2) % sizes.len()])
                    .unwrap();
                idx += 1;
            }
        }));
    }

    // Wait for bounded workers (0, 1, and 3 = fork worker), then stop continuous workers.
    let h_w0 = handles.remove(0);
    let h_w1 = handles.remove(0);
    let h_w2 = handles.remove(0);
    let h_fork = handles.remove(0);
    let h_wp = handles.remove(0);
    let h_trunc = handles.remove(0);

    h_w0.join().expect("mmap/munmap worker 0 panicked");
    h_w1.join().expect("mmap/munmap worker 1 panicked");
    h_fork.join().expect("fork worker panicked");
    stop.store(true, Ordering::Relaxed);
    h_w2.join().expect("fault/copy worker panicked");
    h_wp.join().expect("write_protect worker panicked");
    h_trunc.join().expect("truncate worker panicked");

    // Verify clean teardown with zero leaked rmap entries, zero leaked frames, zero leaked host regions!
    mm.destroy_address_space(&main_thread, as_shared_1).unwrap();
    mm.destroy_address_space(&main_thread, as_shared_2).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_a).unwrap().len(), 0);
    assert_eq!(mm.file_content_rmap_entries(fc_b).unwrap().len(), 0);
    mm.destroy_file_content(&main_thread, fc_a).unwrap();
    mm.destroy_file_content(&main_thread, fc_b).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "zero leaked ExtentPool frames after concurrent stress!"
    );

    drop(main_thread);
    drop(mm);
    drop(pool);
    // Note: quiescence/table regions from other threads may be held only by MmManager which is now dropped.
    assert_eq!(
        host.live_region_count(),
        0,
        "zero leaked MockHost regions after full teardown!"
    );
}

#[test]
fn f3_concurrent_lazy_backing_page_in_vs_truncate_and_write() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let mut data = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8usize {
        data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x40 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data,
        readahead_pages: 2,
        io_error_page: None,
        hole_page: Some(3),
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &main_thread,
            8 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();

    let as_h = mm.create_address_space(&main_thread).unwrap();
    let va = mm
        .mmap_file(
            &main_thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();

    let barrier = Arc::new(Barrier::new(4));
    let mut handles = Vec::new();

    for tid in 0..3u64 {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let mut buf = [0u8; 64];
            for iter in 0..100u64 {
                let p = (iter + tid) % 8;
                let _ = mm.handle_fault(as_h, va + p * PAGE_U64, Access::UNKNOWN);
                let _ = mm.read_file(fc, p * PAGE_U64, &mut buf);
                if iter.is_multiple_of(4) {
                    let _ = mm.write_file(fc, p * PAGE_U64 + 16, &iter.to_le_bytes());
                }
            }
        }));
    }

    {
        let mm = Arc::clone(&mm);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || {
            let _t = mm.quiescence().register();
            barrier.wait();
            let sizes = [8 * PAGE_U64, 5 * PAGE_U64 + 512, 2 * PAGE_U64, 8 * PAGE_U64];
            for iter in 0..60usize {
                mm.truncate_file(fc, sizes[iter % sizes.len()]).unwrap();
            }
        }));
    }

    for h in handles {
        h.join().expect("lazy backing worker panicked");
    }
    assert!(backing.page_in_calls.load(Ordering::Relaxed) > 0);

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    mm.destroy_file_content(&main_thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
    drop(main_thread);
    drop(mm);
    drop(pool);
    assert_eq!(host.live_region_count(), 0);
}
#[test]
fn f3_audit4_map_fixed_error_after_unmap_leaves_no_orphan_active_or_ptes() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&main_thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();
    let old_fc = mm
        .create_file_content_from_bytes(&main_thread, &[0x33u8; PAGE_SIZE])
        .unwrap();
    let fixed_va = 0x2400_0000u64;

    let mut hit_post_unmap_rollback = false;
    for _attempt in 0..20 {
        // Map and fault `old_fc` at `fixed_va` so ActiveRun + hardware PTE are resident.
        let va = mm
            .mmap_file(
                &main_thread,
                as_h,
                fixed_va,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_SHARED | MAP_FIXED,
                old_fc,
                0,
            )
            .unwrap();
        assert_eq!(va, fixed_va);
        let mut probe = [0u8; 8];
        mm.copy_in(as_h, fixed_va, &mut probe).unwrap();
        assert!(platform.lookup_page(pspace, fixed_va).is_some());

        let new_fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x77u8; PAGE_SIZE])
            .unwrap();

        // Hold `old_fc` write lock on main thread so worker's MAP_FIXED passes `get_fc_slot(new_fc)`
        // and `fc_table.is_live(new_fc)`, enters `unmap_vmas_locked(old_fc)`, and blocks waiting for
        // `old_fc`'s lock. Meanwhile destroyer destroys `new_fc`, then main releases `old_fc` lock!
        let old_fc_w = mm
            .file_content_lock()
            .write(mm.file_content_table(), old_fc)
            .unwrap();

        let started = Arc::new(Barrier::new(2));
        let mm_map = Arc::clone(&mm);
        let started_map = Arc::clone(&started);
        let mapper = thread::spawn(move || {
            let t = mm_map.quiescence().register();
            started_map.wait();
            mm_map.mmap_file(
                &t,
                as_h,
                fixed_va,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_SHARED | MAP_FIXED,
                new_fc,
                0,
            )
        });

        started.wait();
        // Give mapper time to pass `fc_table.is_live(new_fc)` and park on `old_fc` lock.
        thread::sleep(Duration::from_millis(5));

        // Destroy `new_fc` on a separate lock-free thread (strictly obeys LockLevel!).
        let mm_dest = Arc::clone(&mm);
        let destroyer = thread::spawn(move || {
            let t = mm_dest.quiescence().register();
            mm_dest.destroy_file_content(&t, new_fc).unwrap();
        });
        destroyer.join().unwrap();

        // Unblock mapper -> finishes `unmap_vmas_locked(old_fc)` then fails `rmap_insert(new_fc)`!
        drop(old_fc_w);
        let res = mapper.join().unwrap();
        assert_eq!(res, Err(MmError::InvalidFileContent));

        if mm.lookup_vma(as_h, fixed_va).unwrap().is_none() {
            hit_post_unmap_rollback = true;
            // Verify ZERO orphan ActiveRun, ZERO orphan hardware PTE, ZERO leaked PendingRmapUnpin!
            assert_eq!(
                mm.installed_prot(as_h, fixed_va).unwrap(),
                None,
                "MAP_FIXED error path must not leave an orphan ActiveRun!"
            );
            assert_eq!(
                mm.backing_slice_for_page(as_h, fixed_va).unwrap(),
                None,
                "MAP_FIXED error path must release displaced ExtentSlice!"
            );
            assert_eq!(
                platform.lookup_page(pspace, fixed_va),
                None,
                "MAP_FIXED error path must unmap live hardware PTE!"
            );
            assert!(
                mm.file_content_rmap_entries(old_fc).unwrap().is_empty(),
                "MAP_FIXED error path must clean up PendingRmapUnpin!"
            );
            assert!(
                matches!(
                    mm.copy_in(as_h, fixed_va, &mut probe),
                    Err(MmError::Fault { .. })
                ),
                "unmapped VA must fault cleanly after failed MAP_FIXED"
            );
            break;
        }
    }

    assert!(
        hit_post_unmap_rollback,
        "test must deterministically exercise post-unmap_vmas_locked rollback path"
    );

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    mm.destroy_file_content(&main_thread, old_fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #5 [HIGH]: populate_backing_page_unlocked must reject file_page_start overflow via
// checked_add and propagate partial-EOF BackingIo/OOM without livelock or slice leaks.
#[test]
fn f3_audit5_populate_backing_overflow_and_partial_eof_error_no_livelock() {
    struct OverflowBacking;
    impl FileBacking for OverflowBacking {
        fn page_in(&self, _file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            let slice = pool.alloc_extent(2)?;
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: u64::MAX - 1,
                slice,
                cow_on_write: false,
            }))
        }
    }

    struct BogusExtentBacking {
        cow_on_write: bool,
        calls: AtomicUsize,
    }
    impl FileBacking for BogusExtentBacking {
        fn page_in(&self, file_page: u64, _pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            let n = self.calls.fetch_add(1, Ordering::Relaxed);
            assert!(
                n < 4,
                "livelock detected in populate_backing_page_unlocked (calls={n})!"
            );
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: file_page,
                slice: ExtentSlice::new(ExtentId(999_999), 0, 1),
                cow_on_write: self.cow_on_write,
            }))
        }
    }

    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Part A: checked_add rejects overflowing `file_page_start + page_count` and releases slice!
    let fc_ov = mm
        .create_file_content_with_backing(
            &thread,
            2 * PAGE_U64,
            Arc::new(OverflowBacking) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(mm.read_file(fc_ov, 0, &mut buf), Err(MmError::BackingIo));
    let va_ov = mm
        .mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_SHARED, fc_ov, 0)
        .unwrap();
    assert_eq!(
        mm.handle_fault(as_h, va_ov, Access::READ),
        Err(FaultError::bus_error(va_ov))
    );
    mm.munmap(&thread, as_h, va_ov, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_ov).unwrap();
    assert_eq!(pool.live_frames(), 1, "overflowing slice must be released");

    // Part B: Partial-EOF page where copy_extent (cow=true) or copy_to_guest (cow=false) fails
    // MUST propagate BackingIo / SIGBUS immediately (zero livelock, zero leaked `fresh` page!).
    for cow in [true, false] {
        let backing = Arc::new(BogusExtentBacking {
            cow_on_write: cow,
            calls: AtomicUsize::new(0),
        });
        let fc_bad = mm
            .create_file_content_with_backing(
                &thread,
                2 * PAGE_U64,
                Arc::clone(&backing) as Arc<dyn FileBacking>,
            )
            .unwrap();
        // Set partial backing_valid_bytes = 5000 (mid-page 1), then regrow to 2 pages.
        mm.truncate_file(fc_bad, 5000).unwrap();
        mm.truncate_file(fc_bad, 2 * PAGE_U64).unwrap();

        assert_eq!(
            mm.read_file(fc_bad, PAGE_U64, &mut buf),
            Err(MmError::BackingIo),
            "partial-EOF error must propagate BackingIo without livelock (cow={cow})"
        );
        let va_bad = mm
            .mmap_file(
                &thread,
                as_h,
                0,
                2 * PAGE_U64,
                Prot::READ,
                MAP_SHARED,
                fc_bad,
                0,
            )
            .unwrap();
        assert_eq!(
            mm.handle_fault(as_h, va_bad + PAGE_U64, Access::READ),
            Err(FaultError::bus_error(va_bad + PAGE_U64)),
            "handle_fault on partial-EOF backing failure must return SIGBUS without livelock (cow={cow})"
        );
        assert_eq!(mm.file_content_extent_for_page(fc_bad, 1).unwrap(), None);
        mm.munmap(&thread, as_h, va_bad, 2 * PAGE_U64).unwrap();
        mm.destroy_file_content(&thread, fc_bad).unwrap();
        assert_eq!(
            pool.live_frames(),
            1,
            "fresh partial-EOF page must be released on failure (cow={cow})"
        );
    }

    mm.destroy_address_space(&thread, as_h).unwrap();
    assert_eq!(pool.live_frames(), 1);
}
// Audit #6 [MEDIUM]: invalidate_rmap_entries_locked must finish processing remaining entries
// when Platform::unmap returns an error. It releases every displaced slice the platform
// confirmed unmapped; the refused mapper's slices are held until its space is destroyed
// (#1962), and that space is unusable from then on.
#[test]
fn f3_audit6_invalidate_rmap_platform_unmap_error_releases_all_slices() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case A: truncate_file with Platform::unmap failing on first mapper -> error propagates,
    // second mapper is STILL invalidated, and ZERO extent refcounts leak!
    let fc_trunc = mm
        .create_file_content_from_bytes(&thread, &[0x11u8; 2 * PAGE_SIZE])
        .unwrap();
    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_trunc,
            0,
        )
        .unwrap();
    let va2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_trunc,
            0,
        )
        .unwrap();
    let mut probe = [0u8; 8];
    mm.copy_in(as1, va1, &mut probe).unwrap();
    mm.copy_in(as1, va1 + PAGE_U64, &mut probe).unwrap();
    mm.copy_in(as2, va2, &mut probe).unwrap();
    mm.copy_in(as2, va2 + PAGE_U64, &mut probe).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.truncate_file(fc_trunc, 0),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    // BOTH address spaces had their ActiveState invalidated!
    assert_eq!(mm.backing_slice_for_page(as1, va1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va2).unwrap(), None);
    mm.munmap(&thread, as1, va1, 2 * PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va2, 2 * PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_trunc).unwrap();
    assert_eq!(
        pool.live_frames(),
        1 + 2,
        "the refused mapper's two pages are held while its space exists"
    );
    let (refused, healthy) = if mm.write_protect_address_space(as1).is_err() {
        (as1, as2)
    } else {
        (as2, as1)
    };
    assert_space_refuses(&mm, &thread, refused, va1);
    mm.write_protect_address_space(healthy).unwrap();
    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "truncate_file Platform::unmap error must leak zero extent refcounts!"
    );
    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case B: write_file copy-up with Platform::unmap failing -> error propagates, zero leaks!
    let fc_wf = mm
        .create_file_content_from_bytes(&thread, &[0x22u8; PAGE_SIZE])
        .unwrap();
    let va_wf1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_wf,
            0,
        )
        .unwrap();
    let va_wf2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_wf,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va_wf1, &mut probe).unwrap();
    mm.copy_in(as2, va_wf2, &mut probe).unwrap();
    mm.write_protect_file_content(fc_wf).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.write_file(fc_wf, 0, &[0x88u8; 16]),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(mm.backing_slice_for_page(as1, va_wf1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va_wf2).unwrap(), None);
    mm.munmap(&thread, as1, va_wf1, PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va_wf2, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_wf).unwrap();
    assert_eq!(
        pool.live_frames(),
        1 + 1,
        "the refused mapper's page is held while its space exists"
    );
    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "write_file copy-up Platform::unmap error must leak zero extent refcounts!"
    );
    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Case C: handle_fault MAP_SHARED copy-up with Platform::unmap failing -> error propagates, zero leaks!
    let fc_flt = mm
        .create_file_content_from_bytes(&thread, &[0x33u8; PAGE_SIZE])
        .unwrap();
    let va_f1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_flt,
            0,
        )
        .unwrap();
    let va_f2 = mm
        .mmap_file(
            &thread,
            as2,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_flt,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va_f1, &mut probe).unwrap();
    mm.copy_in(as2, va_f2, &mut probe).unwrap();
    mm.write_protect_file_content(fc_flt).unwrap();

    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.handle_fault(as1, va_f1, Access::WRITE),
        Err(FaultError::Platform(PlatformError::InvalidArgument))
    );
    mm.munmap(&thread, as1, va_f1, PAGE_U64).unwrap();
    mm.munmap(&thread, as2, va_f2, PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc_flt).unwrap();

    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "handle_fault copy-up Platform::unmap error must leak zero extent refcounts!"
    );
}
/// A refused `munmap` returns its error, keeps the frames the platform may still map
/// until the space is destroyed, and leaves the space unusable (#1962).
#[test]
fn refused_munmap_holds_its_frames_until_the_space_is_destroyed() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let other = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            4 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    // Pages 0, 1 and 3 are installed (two spans); page 2 is never touched.
    for page in [0, 1, 3] {
        mm.handle_fault(as1, va + page * PAGE_U64, Access::WRITE)
            .unwrap();
    }
    assert_eq!(pool.live_frames(), 1 + 3);

    // The first span (pages 0 and 1) is refused; the second (page 3) is unmapped.
    platform.set_fail_next_unmaps(1);
    assert_eq!(
        mm.munmap(&thread, as1, va, 4 * PAGE_U64),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(
        pool.live_frames(),
        1 + 2,
        "the confirmed span is released and the refused one is held"
    );
    assert_space_refuses(&mm, &thread, as1, va);
    mm.write_protect_address_space(other).unwrap();

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
    mm.destroy_address_space(&thread, other).unwrap();
}

/// A refused `mprotect` records the runs the platform confirmed before the refusal,
/// leaves the rest as they were, and leaves the space unusable (#1962).
#[test]
fn refused_mprotect_commits_the_confirmed_runs_and_fails_the_space() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            3 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let (first, second) = (va, va + 2 * PAGE_U64);
    mm.handle_fault(as1, first, Access::WRITE).unwrap();
    mm.handle_fault(as1, second, Access::WRITE).unwrap();
    assert_eq!(mm.installed_prot(as1, first), Ok(Some(rw)));
    assert_eq!(mm.installed_prot(as1, second), Ok(Some(rw)));

    platform.set_fail_protect_at(2);
    assert_eq!(
        mm.mprotect(&thread, as1, va, 3 * PAGE_U64, Prot::READ),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(mm.installed_prot(as1, first), Ok(Some(Prot::READ)));
    assert_eq!(mm.installed_prot(as1, second), Ok(Some(rw)));
    assert_space_refuses(&mm, &thread, as1, first);

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

/// `mprotect` stops at the first refused `protect`: a run after it is neither sent to
/// the platform nor recorded, so the record never claims more than the platform did.
#[test]
fn refused_mprotect_stops_at_the_first_refusal() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            5 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let pages = [va, va + 2 * PAGE_U64, va + 4 * PAGE_U64];
    for page in pages {
        mm.handle_fault(as1, page, Access::WRITE).unwrap();
    }

    let protects = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&protects);
    platform.set_on_protect(Some(move |_, _| {
        seen.fetch_add(1, Ordering::SeqCst);
        false
    }));
    platform.set_fail_protect_at(1);
    assert_eq!(
        mm.mprotect(&thread, as1, va, 5 * PAGE_U64, Prot::READ),
        Err(MmError::Platform(PlatformError::InvalidArgument))
    );
    assert_eq!(protects.load(Ordering::SeqCst), 1);
    for page in pages {
        assert_eq!(mm.installed_prot(as1, page), Ok(Some(rw)));
    }

    mm.destroy_address_space(&thread, as1).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

/// Dropping the manager releases the frames a refused `munmap` left held.
#[test]
fn dropping_the_manager_releases_the_frames_of_a_refused_munmap() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = HookPlatform::new(MockPlatform::new_arm64_ptrace(host));
    let mm = one_page_fault_mm(&pool, &platform);
    let thread = mm.quiescence().register();
    let rw = Prot::READ.union(Prot::WRITE);

    let as1 = mm.create_address_space(&thread).unwrap();
    let va = mm
        .mmap_anonymous(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            rw,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.handle_fault(as1, va, Access::WRITE).unwrap();
    mm.handle_fault(as1, va + PAGE_U64, Access::WRITE).unwrap();

    platform.set_fail_next_unmaps(1);
    assert!(mm.munmap(&thread, as1, va, 2 * PAGE_U64).is_err());
    assert!(pool.live_frames() > 1);

    drop(thread);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

// Audit #7 [MEDIUM]: fork_cow races with (a) truncate(shrink)+truncate(regrow) ABA and
// (b) munmap+destroy_file_content must never install stale CoW-private pages or dangling VMAs.
