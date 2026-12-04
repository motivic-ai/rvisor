#![forbid(unsafe_code)]

//! Package F3 partial-page EOF zeroing, lazy `FileBacking`, VMA splits/trims/Rule H2,
//! rmap coverage, tombstone destroy, descending fault coalesce, and deferred release tests.

mod common;
mod file_mapping_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, MAP_SHARED, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_core::kind::FileContent;
use rvisor_kernel_core::{Access, GuestRange, Prot, SpaceId};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FileBacking, FileExtentInit, MappingKind, MmConfig, MmError, MmManager,
};
use rvisor_kernel_table::{Handle, QuiescenceDomain, TableSet};
use std::sync::{Arc, Barrier};
use std::thread;

use common::{MockPlatform, PlatformOpKind, mock_host};
use file_mapping_common::{HookPlatform, PAGE_U64, TestLazyBacking};

#[test]
fn f3_partial_page_eof_zeroing_and_lazy_file_backing_lock_free() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&thread).unwrap();

    // Part A: Partial-page EOF zeroing on shrink (6000 -> 5000) both writable and cow_on_write!
    let fc = mm
        .create_file_content_from_bytes(&thread, &[0xAAu8; 6000])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    // Fault page 1, write-protect fc, then shrink 6000 -> 5000 (triggers copy-up + tail zeroing!).
    let mut probe = [0u8; 16];
    mm.copy_in(as_h, va + 5000, &mut probe).unwrap();
    assert_eq!(probe, [0xAA; 16]);
    mm.write_protect_file_content(fc).unwrap();
    mm.truncate_file(fc, 5000).unwrap();

    // Bytes 4096..5000 preserved (0xAA), bytes 5000..8192 zeroed!
    let mut page1 = vec![0xFFu8; PAGE_SIZE];
    mm.copy_in(as_h, va + PAGE_U64, &mut page1).unwrap();
    assert!(page1[..904].iter().all(|&b| b == 0xAA));
    assert!(page1[904..].iter().all(|&b| b == 0x00));

    // Guest scribbles 0xEE past EOF at offset 5500 via MAP_SHARED, then file grows to 8192:
    // newly extended bytes 5000..8192 MUST be zeroed, never exposing stale 0xEE!
    mm.copy_out(as_h, va + 5500, &[0xEEu8; 64]).unwrap();
    mm.truncate_file(fc, 8192).unwrap();
    let mut extended = [0xFFu8; 64];
    assert_eq!(mm.read_file(fc, 5500, &mut extended).unwrap(), 64);
    assert!(extended.iter().all(|&b| b == 0));

    mm.munmap(&thread, as_h, va, 2 * PAGE_U64).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();

    // Part B: Pluggable lazy FileBacking (verifies held_lock_count() == 0, read-ahead, holes,
    // I/O errors, partial overwrite page-in, and truncate+regrow non-resurrection!).
    let mut backing_bytes = vec![0u8; 5 * PAGE_SIZE];
    for p in 0..5usize {
        backing_bytes[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x30 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data: backing_bytes,
        readahead_pages: 2,
        io_error_page: Some(4),
        hole_page: Some(2),
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc_lazy = mm
        .create_file_content_with_backing(
            &thread,
            5 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    assert_eq!(mm.file_content_info(fc_lazy).unwrap().cached_pages, 0);
    assert!(mm.file_content_info(fc_lazy).unwrap().has_backing);

    let va_lazy = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            5 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_lazy,
            0,
        )
        .unwrap();

    // Reading page 0 faults lazily via backing (2-page read-ahead populates pages 0 and 1!).
    let mut b0 = [0u8; 8];
    mm.copy_in(as_h, va_lazy, &mut b0).unwrap();
    assert_eq!(b0, [0x30; 8]);
    assert_eq!(backing.page_in_calls.load(Ordering::Relaxed), 1);
    assert_eq!(mm.file_content_info(fc_lazy).unwrap().cached_pages, 2);

    // Page 2 is an explicit hole from backing -> faults to zeros!
    let mut b2 = [0xFFu8; 8];
    mm.copy_in(as_h, va_lazy + 2 * PAGE_U64, &mut b2).unwrap();
    assert_eq!(b2, [0x00; 8]);

    // Partial write_file on uncached backing page 3 pages-in page 3 first (preserving untouched bytes!).
    mm.write_file(fc_lazy, 3 * PAGE_U64 + 10, &[0x77; 4])
        .unwrap();
    let mut b3 = [0u8; 20];
    mm.read_file(fc_lazy, 3 * PAGE_U64, &mut b3).unwrap();
    assert_eq!(&b3[0..10], &[0x33; 10]);
    assert_eq!(&b3[10..14], &[0x77; 4]);
    assert_eq!(&b3[14..20], &[0x33; 6]);

    // Page 4 returns BackingIo -> handle_fault delivers SIGBUS!
    assert_eq!(
        mm.handle_fault(as_h, va_lazy + 4 * PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_lazy + 4 * PAGE_U64))
    );

    // Truncate a fresh lazy file from 3 pages -> 5000 bytes -> regrow to 3 pages:
    // untouched page 1 tail (5000..8192) and page 2 (8192..12288) MUST NOT resurrect old backing bytes!
    let backing2 = Arc::new(TestLazyBacking {
        data: vec![0x55u8; 3 * PAGE_SIZE],
        readahead_pages: 2,
        io_error_page: None,
        hole_page: None,
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc_lazy2 = mm
        .create_file_content_with_backing(&thread, 3 * PAGE_U64, backing2 as Arc<dyn FileBacking>)
        .unwrap();
    mm.truncate_file(fc_lazy2, 5000).unwrap();
    mm.truncate_file(fc_lazy2, 3 * PAGE_U64).unwrap();
    let mut check = vec![0xFFu8; 3 * PAGE_SIZE];
    assert_eq!(
        mm.read_file(fc_lazy2, 0, &mut check).unwrap(),
        3 * PAGE_SIZE
    );
    assert!(check[..5000].iter().all(|&b| b == 0x55));
    assert!(check[5000..].iter().all(|&b| b == 0x00));

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc_lazy).unwrap();
    mm.destroy_file_content(&thread, fc_lazy2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// =============================================================================
// 8. Validation, Rule H2, MAP_FIXED replacement, munmap/mprotect splits & trims
// =============================================================================

#[test]
fn f3_mmap_file_validation_splits_trims_mprotect_and_rule_h2() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as_h = mm.create_address_space(&thread).unwrap();

    // 6-page file where each page carries its page index in bytes 0..8.
    let mut data = vec![0u8; 6 * PAGE_SIZE];
    for p in 0..6u64 {
        let off = (p as usize) * PAGE_SIZE;
        data[off..off + 8].copy_from_slice(&(0x5000 + p).to_le_bytes());
    }
    let fc1 = mm.create_file_content_from_bytes(&thread, &data).unwrap();
    let fc2 = mm
        .create_file_content_from_bytes(&thread, &[0x99u8; 2 * PAGE_SIZE])
        .unwrap();

    // Argument validation checks:
    // - Unaligned file_offset
    assert_eq!(
        mm.mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, MAP_SHARED, fc1, 123),
        Err(MmError::InvalidArgument)
    );
    // - Offset overflow
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ,
            MAP_SHARED,
            fc1,
            u64::MAX - PAGE_U64 + 1
        ),
        Err(MmError::InvalidArgument)
    );
    // - MAP_ANONYMOUS rejected in mmap_file
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_ANONYMOUS,
            fc1,
            0
        ),
        Err(MmError::InvalidArgument)
    );
    // - Both or neither MAP_PRIVATE / MAP_SHARED
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_SHARED,
            fc1,
            0
        ),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        mm.mmap_file(&thread, as_h, 0, PAGE_U64, Prot::READ, 0, fc1, 0),
        Err(MmError::InvalidArgument)
    );
    // - Invalid FileContent handle
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED,
            Handle::<FileContent>::INVALID,
            0
        ),
        Err(MmError::InvalidFileContent)
    );
    // - Rule H2 reserved holes & trampoline rejected
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            ARM64_LAYOUT.sigreturn_trampoline_page,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED,
            fc1,
            0
        ),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED,
            fc1,
            0
        ),
        Err(MmError::RuleH2Violation)
    );

    // Map all 6 pages of fc1 at a fixed user address.
    let base = 0x0000_0000_3000_0000u64;
    assert_eq!(
        mm.mmap_file_abi(
            &thread,
            as_h,
            base,
            6 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_SHARED | MAP_FIXED_NOREPLACE,
            fc1,
            0,
        )
        .unwrap(),
        base
    );
    let info = mm.lookup_vma(as_h, base).unwrap().unwrap();
    assert_eq!(info.kind, MappingKind::File);
    assert_eq!(info.file_content, fc1);
    assert_eq!(info.file_offset, 0);

    // MAP_FIXED_NOREPLACE onto existing VMA fails with Exists.
    assert_eq!(
        mm.mmap_file(
            &thread,
            as_h,
            base,
            PAGE_U64,
            Prot::READ,
            MAP_SHARED | MAP_FIXED_NOREPLACE,
            fc2,
            0
        ),
        Err(MmError::Exists)
    );

    // 1. munmap middle split: unmap [page 2, page 4) -> leaves [0..2) and [4..6) with file_offset = 4*4096!
    mm.munmap(&thread, as_h, base + 2 * PAGE_U64, 2 * PAGE_U64)
        .unwrap();
    let rmap = mm.file_content_rmap_entries(fc1).unwrap();
    assert_eq!(rmap.len(), 2);
    assert_eq!((rmap[0].file_page_start, rmap[0].file_page_end), (0, 2));
    assert_eq!((rmap[1].file_page_start, rmap[1].file_page_end), (4, 6));
    assert_eq!(
        mm.read_guest_u64(as_h, base + 4 * PAGE_U64).unwrap(),
        0x5004
    );
    assert_eq!(
        mm.read_guest_u64(as_h, base + 5 * PAGE_U64).unwrap(),
        0x5005
    );

    // 2. munmap left trim: unmap [page 0, page 1) -> left VMA becomes [page 1, page 2) with file_offset = 4096!
    mm.munmap(&thread, as_h, base, PAGE_U64).unwrap();
    let vma1 = mm.lookup_vma(as_h, base + PAGE_U64).unwrap().unwrap();
    assert_eq!(vma1.file_offset, PAGE_U64);
    assert_eq!(mm.read_guest_u64(as_h, base + PAGE_U64).unwrap(), 0x5001);

    // 3. mprotect boundary split on [page 4, page 6) at page 5 -> rmap splits into 3 entries!
    mm.mprotect(&thread, as_h, base + 5 * PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 3);
    assert_eq!(
        mm.lookup_vma(as_h, base + 5 * PAGE_U64)
            .unwrap()
            .unwrap()
            .file_offset,
        5 * PAGE_U64
    );
    // Write-protect fc1, then mprotect page 5 back to RW: installed_prot MUST stay RO until fault!
    mm.write_protect_file_content(fc1).unwrap();
    mm.mprotect(
        &thread,
        as_h,
        base + 5 * PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();
    assert_eq!(
        mm.installed_prot(as_h, base + 5 * PAGE_U64).unwrap(),
        Some(Prot::READ),
        "mprotect must not directly grant WRITE onto a cow_on_write MAP_SHARED file page"
    );

    // 4. MAP_FIXED replacing [page 4, page 6) with fc2 cleanly removes fc1's 2 rmap entries!
    mm.mmap_file(
        &thread,
        as_h,
        base + 4 * PAGE_U64,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_SHARED | MAP_FIXED,
        fc2,
        0,
    )
    .unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 1);
    assert_eq!(mm.file_content_rmap_entries(fc2).unwrap().len(), 1);
    assert_eq!(
        mm.read_guest_u64(as_h, base + 4 * PAGE_U64).unwrap(),
        0x9999_9999_9999_9999
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc1).unwrap().len(), 0);
    assert_eq!(mm.file_content_rmap_entries(fc2).unwrap().len(), 0);
    mm.destroy_file_content(&thread, fc1).unwrap();
    mm.destroy_file_content(&thread, fc2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}
#[test]
fn f3_audit2_rmap_stays_covered_across_platform_unmap() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let thread = mm.quiescence().register();

    // Case A: munmap holds a temporary PendingRmapUnpin during Platform::unmap.
    let fc1 = mm
        .create_file_content_from_bytes(&thread, &[0x41u8; 2 * PAGE_SIZE])
        .unwrap();
    let as1 = mm.create_address_space(&thread).unwrap();
    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc1,
            0,
        )
        .unwrap();
    // Fault both pages so Platform::unmap is invoked.
    let mut probe = [0u8; 8];
    mm.copy_in(as1, va1, &mut probe).unwrap();
    mm.copy_in(as1, va1 + PAGE_U64, &mut probe).unwrap();

    let enter_unmap = Arc::new(Barrier::new(2));
    let resume_unmap = Arc::new(Barrier::new(2));
    {
        let enter = Arc::clone(&enter_unmap);
        let resume = Arc::clone(&resume_unmap);
        platform.set_on_unmap(Some(move |_space: SpaceId, _range: GuestRange| {
            enter.wait();
            resume.wait();
            true
        }));
    }

    let mm_obs = Arc::clone(&mm);
    let enter_obs = Arc::clone(&enter_unmap);
    let resume_obs = Arc::clone(&resume_unmap);
    let observer = thread::spawn(move || {
        let t_obs = mm_obs.quiescence().register();
        enter_obs.wait();
        // While Platform::unmap is in flight, rmap MUST still cover the unmapped range
        // and destroy_file_content MUST return Busy!
        let rmap = mm_obs.file_content_rmap_entries(fc1).unwrap();
        assert!(
            !rmap.is_empty(),
            "rmap must stay non-empty while Platform::unmap is in flight"
        );
        assert_eq!(
            mm_obs.destroy_file_content(&t_obs, fc1),
            Err(MmError::Busy),
            "destroy_file_content must see PendingRmapUnpin and return Busy during Platform::unmap"
        );
        resume_obs.wait();
    });

    mm.munmap(&thread, as1, va1, 2 * PAGE_U64).unwrap();
    observer.join().unwrap();

    // After munmap returns, the temporary unpin MUST be cleaned up so rmap is empty!
    assert!(mm.file_content_rmap_entries(fc1).unwrap().is_empty());
    mm.destroy_file_content(&thread, fc1).unwrap();

    // Case B: destroy_address_space keeps PendingRmapUnpin alive across
    // Platform::destroy_address_space (until all guest mappings are revoked).
    let fc2 = mm
        .create_file_content_from_bytes(&thread, &[0x42u8; PAGE_SIZE])
        .unwrap();
    let va2 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc2,
            0,
        )
        .unwrap();
    mm.copy_in(as1, va2, &mut probe).unwrap();

    let enter2 = Arc::new(Barrier::new(2));
    let resume2 = Arc::new(Barrier::new(2));
    {
        let enter = Arc::clone(&enter2);
        let resume = Arc::clone(&resume2);
        platform.set_on_destroy_address_space(Some(move |_space: SpaceId| {
            enter.wait();
            resume.wait();
            true
        }));
    }
    let mm_obs2 = Arc::clone(&mm);
    let enter_obs2 = Arc::clone(&enter2);
    let resume_obs2 = Arc::clone(&resume2);
    let observer2 = thread::spawn(move || {
        let t_obs = mm_obs2.quiescence().register();
        enter_obs2.wait();
        assert_eq!(
            mm_obs2.destroy_file_content(&t_obs, fc2),
            Err(MmError::Busy)
        );
        resume_obs2.wait();
    });

    mm.destroy_address_space(&thread, as1).unwrap();
    observer2.join().unwrap();
    assert!(mm.file_content_rmap_entries(fc2).unwrap().is_empty());
    mm.destroy_file_content(&thread, fc2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #3 [HIGH]: destroy_file_content sets tombstone & removes fc_slot under fc_w so
// concurrent writers / readers / mappers / cloners / double-destroys never leak extents.
#[test]
fn f3_audit3_concurrent_destroy_file_content_tombstone_no_extent_leak() {
    let host = mock_host();
    let _guard = host.exclusive_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&main_thread).unwrap();

    for iter in 0..40u64 {
        let fc = if iter.is_multiple_of(2) {
            mm.create_file_content_from_bytes(&main_thread, &[0x55u8; 2 * PAGE_SIZE])
                .unwrap()
        } else {
            let backing = Arc::new(TestLazyBacking {
                data: vec![0x66u8; 2 * PAGE_SIZE],
                readahead_pages: 1,
                io_error_page: None,
                hole_page: Some(1),
                cow_on_write: true,
                page_in_calls: AtomicUsize::new(0),
            });
            mm.create_file_content_with_backing(
                &main_thread,
                2 * PAGE_U64,
                backing as Arc<dyn FileBacking>,
            )
            .unwrap()
        };

        let barrier = Arc::new(Barrier::new(5));
        let mut workers = Vec::new();

        // Worker 0: destroy_file_content (racing with everything else).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let _ = mm.destroy_file_content(&t, fc);
            }));
        }
        // Worker 1: duplicate destroy_file_content.
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let _ = mm.destroy_file_content(&t, fc);
            }));
        }
        // Worker 2: write_file + truncate_file.
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let _t = mm.quiescence().register();
                b.wait();
                let _ = mm.write_file(fc, 0, &[0x99u8; PAGE_SIZE]);
                let _ = mm.write_file(fc, PAGE_U64 + 8, &[0x77u8; 32]);
                let _ = mm.truncate_file(fc, PAGE_U64);
            }));
        }
        // Worker 3: read_file + clone_file_content (cleanly destroying clone if it succeeded).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                let mut buf = [0u8; 64];
                let _ = mm.read_file(fc, 0, &mut buf);
                if let Ok(cloned) = mm.clone_file_content(&t, fc) {
                    mm.destroy_file_content(&t, cloned).unwrap();
                }
            }));
        }
        // Worker 4: mmap_file + munmap (cleanly unmapping if mmap succeeded).
        {
            let mm = Arc::clone(&mm);
            let b = Arc::clone(&barrier);
            workers.push(thread::spawn(move || {
                let t = mm.quiescence().register();
                b.wait();
                if let Ok(va) = mm.mmap_file(
                    &t,
                    as_h,
                    0,
                    PAGE_U64,
                    Prot::READ.union(Prot::WRITE),
                    MAP_SHARED,
                    fc,
                    0,
                ) {
                    let _ = mm.munmap(&t, as_h, va, PAGE_U64);
                }
            }));
        }

        for w in workers {
            w.join().expect("destroy race worker panicked");
        }

        // If destroy lost to mmap (returned Busy), destroy fc now so every iteration reaches 0.
        match mm.destroy_file_content(&main_thread, fc) {
            Ok(()) | Err(MmError::InvalidFileContent) => {}
            Err(other) => panic!("unexpected cleanup error on iter {iter}: {other:?}"),
        }
        assert_eq!(
            mm.file_content_info(fc),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject file_content_info"
        );
        assert_eq!(
            mm.write_file(fc, 0, &[1u8; 8]),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject write_file"
        );
        assert_eq!(
            mm.read_file(fc, 0, &mut [0u8; 8]),
            Err(MmError::InvalidFileContent),
            "destroyed fc must reject read_file"
        );
    }

    mm.destroy_address_space(&main_thread, as_h).unwrap();
    assert_eq!(
        pool.live_frames(),
        1,
        "zero leaked frames after concurrent destroy_file_content stress"
    );
    drop(main_thread);
    drop(mm);
    drop(pool);
    assert_eq!(
        host.live_region_count(),
        0,
        "zero leaked MockHost regions after teardown"
    );
}

// Audit #4 [HIGH]: MAP_FIXED error path after unmap_vmas_locked MUST still unmap active runs,
// unmap hardware PTEs, release extent slices, bump mapping_seq, and clear PendingRmapUnpins.
#[test]
fn f3_audit8_create_file_content_from_extents_rejects_past_eof() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let s1 = pool.alloc_extent(1).unwrap();
    let s2 = pool.alloc_extent(2).unwrap();
    let frames_with_caller_slices = pool.live_frames();

    // 1. 1-page extent on 0-byte file -> rejected!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            0,
            &[FileExtentInit {
                file_page: 0,
                slice: s1,
                share_ref: true,
                cow_on_write: true,
            }],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(
        !pool.is_shared(s1),
        "rejected share_ref must not leak refcount on s1"
    );

    // 2. 2-page extent on 1-page file -> rejected!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: s2,
                share_ref: true,
                cow_on_write: true,
            }],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(!pool.is_shared(s2));

    // 3. Valid page 0 (share_ref=true) + past-EOF page 1 on 1-page file -> rejected AND page 0
    //    share_ref cleanly released!
    assert_eq!(
        mm.create_file_content_from_extents(
            &thread,
            PAGE_U64,
            &[
                FileExtentInit {
                    file_page: 0,
                    slice: s1,
                    share_ref: true,
                    cow_on_write: true,
                },
                FileExtentInit {
                    file_page: 1,
                    slice: s2,
                    share_ref: true,
                    cow_on_write: true,
                },
            ],
        ),
        Err(MmError::InvalidArgument)
    );
    assert!(!pool.is_shared(s1));
    assert!(!pool.is_shared(s2));
    assert_eq!(pool.live_frames(), frames_with_caller_slices);

    // 4. 2-page extent on (PAGE_SIZE + 1)-byte file (valid_file_pages == 2) -> accepted!
    let fc_ok = mm
        .create_file_content_from_extents(
            &thread,
            PAGE_U64 + 1,
            &[FileExtentInit {
                file_page: 0,
                slice: s2,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();
    assert!(pool.is_shared(s2));
    mm.destroy_file_content(&thread, fc_ok).unwrap();
    assert!(!pool.is_shared(s2));

    pool.release_range(s1).unwrap();
    pool.release_range(s2).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Regression for ActiveState::insert (false, true) right-coalescing updating `right.file_page`.
#[test]
fn f3_descending_fault_coalesce_preserves_file_page_for_rmap_and_truncate() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    // Contiguous 2-page extent (`file_page 0..2`) shared between as1 and as2.
    let mut initial = vec![0xAAu8; 2 * PAGE_SIZE];
    initial[PAGE_SIZE..].fill(0xBBu8);
    let fc = mm
        .create_file_content_from_bytes(&thread, &initial)
        .unwrap();

    let va1 = mm
        .mmap_file(
            &thread,
            as1,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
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
            fc,
            0,
        )
        .unwrap();

    // Fault page 1 FIRST, then page 0 SECOND (descending order -> triggers `(false, true)` right-coalesce!).
    mm.handle_fault(as1, va1 + PAGE_U64, Access::READ).unwrap();
    mm.handle_fault(as1, va1, Access::READ).unwrap();
    mm.handle_fault(as2, va2 + PAGE_U64, Access::READ).unwrap();
    mm.handle_fault(as2, va2, Access::READ).unwrap();

    // 1. write_protect_file_content must write-protect BOTH coalesced pages!
    mm.write_protect_file_content(fc).unwrap();
    // Write through as1 page 0 (triggers copy-up + synchronous peer invalidation on as2!).
    mm.handle_fault(as1, va1, Access::WRITE).unwrap();
    mm.copy_out(as1, va1, &[0xCCu8; 16]).unwrap();

    // as2 MUST have been invalidated and observe the updated bytes (Hazard A:F6!).
    let mut seen = [0u8; 16];
    mm.copy_in(as2, va2, &mut seen).unwrap();
    assert_eq!(seen, [0xCCu8; 16]);

    // 2. Truncate to 1 page -> page 1 MUST be unmapped and fault with SIGBUS!
    mm.truncate_file(fc, PAGE_U64).unwrap();
    assert_eq!(
        mm.backing_slice_for_page(as1, va1 + PAGE_U64).unwrap(),
        None
    );
    assert_eq!(
        mm.backing_slice_for_page(as2, va2 + PAGE_U64).unwrap(),
        None
    );
    assert_eq!(
        mm.handle_fault(as2, va2 + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va2 + PAGE_U64))
    );

    // 3. Truncate to 0 -> page 0 MUST also be unmapped and fault with SIGBUS!
    mm.truncate_file(fc, 0).unwrap();
    assert_eq!(mm.backing_slice_for_page(as1, va1).unwrap(), None);
    assert_eq!(mm.backing_slice_for_page(as2, va2).unwrap(), None);
    assert_eq!(
        mm.handle_fault(as1, va1, Access::READ),
        Err(FaultError::bus_error(va1))
    );

    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

#[test]
fn f3_release_file_content_defers_destroy_until_last_mapping_goes() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let base = pool.live_frames();

    let unmapped = mm
        .create_file_content_from_bytes(&thread, &[1u8; PAGE_SIZE])
        .unwrap();
    mm.release_file_content(&thread, unmapped).unwrap();
    assert!(
        mm.file_content_size(unmapped).is_err(),
        "unmapped: destroyed now"
    );
    assert_eq!(pool.live_frames(), base);

    let fc = mm
        .create_file_content_from_bytes(&thread, &[7u8; 2 * PAGE_SIZE])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let child = mm.fork_cow(&thread, as_h).unwrap();
    mm.release_file_content(&thread, fc).unwrap();
    mm.write_guest_u64(as_h, va + PAGE_U64, 0xfeed).unwrap();
    assert_eq!(mm.read_guest_u64(child, va + PAGE_U64).unwrap(), 0xfeed);

    mm.munmap(&thread, as_h, va, PAGE_U64).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    assert_eq!(
        mm.file_content_size(fc).unwrap(),
        2 * PAGE_U64,
        "still mapped"
    );
    mm.munmap(&thread, as_h, va + PAGE_U64, PAGE_U64).unwrap();
    assert!(mm.file_content_size(fc).is_err(), "last munmap destroys it");
    assert_eq!(pool.live_frames(), base);
    mm.destroy_address_space(&thread, as_h).unwrap();
}

/// Issue 347: a snapshot reads a clean `MAP_PRIVATE` file page through its frozen extent,
/// so after `write_protect_address_space` a `write_file` must copy up, not write in place.
#[test]
fn f3_destroy_address_space_skips_per_run_unmap_and_leaks_zero_frames() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 4,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let fc = mm
        .create_file_content_from_bytes(&thread, &[0x77u8; 16 * PAGE_SIZE])
        .unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            16 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    // Fault multiple runs across the VMA.
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    mm.handle_fault(as_h, va + 8 * PAGE_U64, Access::READ)
        .unwrap();
    mm.handle_fault(as_h, va + 12 * PAGE_U64, Access::WRITE)
        .unwrap();
    let _ = platform.take_events();

    // destroy_address_space tears down the platform space in one shot without per-run Platform::unmap!
    mm.destroy_address_space(&thread, as_h).unwrap();
    let unmaps: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Unmap)
        .collect();
    assert!(
        unmaps.is_empty(),
        "destroy_address_space must not issue per-run Platform::unmap RPCs"
    );
    assert!(mm.file_content_rmap_entries(fc).unwrap().is_empty());

    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}
