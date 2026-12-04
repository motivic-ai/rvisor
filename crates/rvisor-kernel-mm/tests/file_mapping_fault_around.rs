#![forbid(unsafe_code)]

//! Package F3 file fault-around, prefault, and extent insertion integration tests.

mod common;
mod file_mapping_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_abi::mm::{MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_abi::signal::{BUS_ADRERR, SIGBUS};
use rvisor_kernel_core::{Access, GuestRange, Prot};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultResolution, FileBacking, FileExtentInit, MmConfig, MmError, MmManager, PageInExtent,
    PageInOutcome,
};
use rvisor_kernel_table::{QuiescenceDomain, TableSet, held_lock_count};
use std::sync::Arc;

use common::{MockPlatform, PlatformOpKind, mock_host};
use file_mapping_common::{HookPlatform, PAGE_U64, TestLazyBacking};

#[test]
fn f3_file_fault_around_contiguous_single_map_and_lock_discipline() {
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
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // 16 contiguous pages with distinct u64 per page.
    let mut bytes = vec![0u8; 16 * PAGE_SIZE];
    for p in 0..16u64 {
        let off = (p as usize) * PAGE_SIZE;
        bytes[off..off + 8].copy_from_slice(&(0x1000_0000u64 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();

    let base = 0x0000_0000_2000_0000u64; // aligned to 8 * 4 KiB
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            16 * PAGE_U64,
            Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    assert_eq!(va, base);
    let _ = platform.take_events();

    // Read fault on page 0 -> maps pages 0..8 in ONE Platform::map with READ|EXEC (no WRITE)
    // and only AddressSpaceActive held (held_locks == 1, FileContent NOT held across map).
    let res = mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(
        res,
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::READ.union(Prot::EXEC),
        }
    );
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 8 * PAGE_U64));
    assert_eq!(map_events[0].prot, Some(Prot::READ.union(Prot::EXEC)));
    assert_eq!(map_events[0].held_locks, 1);

    for p in 0..8u64 {
        assert_eq!(
            mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(),
            Some(Prot::READ.union(Prot::EXEC))
        );
        assert_eq!(
            mm.read_guest_u64(as_h, va + p * PAGE_U64).unwrap(),
            0x1000_0000u64 + p
        );
    }
    // Page 8 is in the next aligned window and was NOT mapped yet.
    assert_eq!(mm.installed_prot(as_h, va + 8 * PAGE_U64).unwrap(), None);

    // Subsequent write to a fault-around page (page 5) breaks CoW without mutating FileContent.
    let cow = mm
        .handle_fault(as_h, va + 5 * PAGE_U64, Access::WRITE)
        .unwrap();
    assert_eq!(
        cow,
        FaultResolution::CowBroken {
            page_va: va + 5 * PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE).union(Prot::EXEC),
        }
    );
    mm.write_guest_u64(as_h, va + 5 * PAGE_U64, 0xDEAD_BEEF)
        .unwrap();
    let mut fc_buf = [0u8; 8];
    mm.read_file(fc, 5 * PAGE_U64, &mut fc_buf).unwrap();
    assert_eq!(u64::from_le_bytes(fc_buf), 0x1000_0005u64);

    // file_fault_around_pages = 1 restores strict single-page mapping.
    let ts1 = TableSet::new(QuiescenceDomain::new());
    let mm1 = MmManager::new(
        &ts1,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 1,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let t1 = mm1.quiescence().register();
    let as1 = mm1.create_address_space(&t1).unwrap();
    let fc1 = mm1.create_file_content_from_bytes(&t1, &bytes).unwrap();
    let va1 = mm1
        .mmap_file(
            &t1,
            as1,
            base,
            16 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc1,
            0,
        )
        .unwrap();
    let _ = platform.take_events();
    mm1.handle_fault(as1, va1, Access::READ).unwrap();
    let map1: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map1.len(), 1);
    assert_eq!(map1[0].range, GuestRange::new(va1, PAGE_U64));
    assert_eq!(mm1.installed_prot(as1, va1 + PAGE_U64).unwrap(), None);

    mm1.destroy_address_space(&t1, as1).unwrap();
    mm1.destroy_file_content(&t1, fc1).unwrap();
    drop(mm1);

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_does_not_overfetch_lazy_backing() {
    let host = mock_host();
    let _guard = host.shared_guard();

    struct SinglePageCountingBacking {
        calls: AtomicUsize,
    }

    impl FileBacking for SinglePageCountingBacking {
        fn page_in(&self, file_page: u64, pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            assert_eq!(held_lock_count(), 0);
            self.calls.fetch_add(1, Ordering::SeqCst);
            let slice = pool.alloc_extent(1)?;
            let mut page = [0u8; PAGE_SIZE];
            page[..8].copy_from_slice(&(0x5555_0000u64 + file_page).to_le_bytes());
            pool.copy_to_guest(slice.extent, slice.byte_offset(), &page)
                .map_err(|_| MmError::BackingIo)?;
            Ok(PageInOutcome::Loaded(PageInExtent {
                file_page_start: file_page,
                slice,
                cow_on_write: true,
            }))
        }
    }

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 16,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let backing = Arc::new(SinglePageCountingBacking {
        calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            16 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            16 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(backing.calls.load(Ordering::SeqCst), 1);
    assert_eq!(mm.installed_prot(as_h, va + PAGE_U64).unwrap(), None);

    mm.handle_fault(as_h, va + 4 * PAGE_U64, Access::READ)
        .unwrap();
    assert_eq!(backing.calls.load(Ordering::SeqCst), 2);
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0x5555_0000);
    assert_eq!(
        mm.read_guest_u64(as_h, va + 4 * PAGE_U64).unwrap(),
        0x5555_0004
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_clamps_to_file_size_and_preserves_sigbus() {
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
            file_fault_around_pages: 16,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // 3 full pages + 17 bytes => 4 valid pages; map a 10-page VMA over it.
    let file_len = 3 * PAGE_SIZE + 17;
    let fc = mm
        .create_file_content_from_bytes(&thread, &vec![0xABu8; file_len])
        .unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            10 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    let _ = platform.take_events();

    mm.handle_fault(as_h, va, Access::READ).unwrap();
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 4 * PAGE_U64));
    for p in 0..4u64 {
        assert_eq!(
            mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(),
            Some(Prot::READ)
        );
    }
    for p in 4..10u64 {
        assert_eq!(mm.installed_prot(as_h, va + p * PAGE_U64).unwrap(), None);
    }

    // Faulting at page 4 (past file_size) MUST deliver SIGBUS / BUS_ADRERR.
    let err = mm
        .handle_fault(as_h, va + 4 * PAGE_U64, Access::READ)
        .unwrap_err();
    let si = err.to_siginfo().unwrap();
    assert_eq!(si.signo, SIGBUS);
    assert_eq!(si.code, BUS_ADRERR);

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_preserves_existing_cow_private_pages() {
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
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let mut bytes = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8u64 {
        let off = (p as usize) * PAGE_SIZE;
        bytes[off..off + 8].copy_from_slice(&(0x2222_0000u64 + p).to_le_bytes());
    }
    let fc = mm.create_file_content_from_bytes(&thread, &bytes).unwrap();
    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    // CoW-break page 1 first with private data.
    mm.handle_fault(as_h, va + PAGE_U64, Access::WRITE).unwrap();
    mm.write_guest_u64(as_h, va + PAGE_U64, 0xCAFE_BABE_0001)
        .unwrap();

    // Fault page 0 -> clamped to [0, 1), never overwriting page 1!
    let _ = platform.take_events();
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    let ev0: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(ev0.len(), 1);
    assert_eq!(ev0[0].range, GuestRange::new(va, PAGE_U64));

    // Fault page 2 -> clamped to [2, 8), never overwriting page 1!
    mm.handle_fault(as_h, va + 2 * PAGE_U64, Access::READ)
        .unwrap();
    let ev2: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(ev2.len(), 1);
    assert_eq!(
        ev2[0].range,
        GuestRange::new(va + 2 * PAGE_U64, 6 * PAGE_U64)
    );

    // Page 1 MUST keep its private CoW data and RW protection.
    assert_eq!(
        mm.installed_prot(as_h, va + PAGE_U64).unwrap(),
        Some(Prot::READ.union(Prot::WRITE))
    );
    assert_eq!(
        mm.read_guest_u64(as_h, va + PAGE_U64).unwrap(),
        0xCAFE_BABE_0001
    );
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0x2222_0000);
    assert_eq!(
        mm.read_guest_u64(as_h, va + 7 * PAGE_U64).unwrap(),
        0x2222_0007
    );

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_file_fault_around_map_shared_ro_preserves_write_dirty_tracking() {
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
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Build an 8-page read-only / cow_on_write base extent (as in extentfs/base image).
    let base_slice = pool.alloc_extent(8).unwrap();
    for p in 0..8u64 {
        pool.write_u64(base_slice.extent, p * PAGE_U64, 0x3333_0000u64 + p)
            .unwrap();
    }
    let fc = mm
        .create_file_content_from_extents(
            &thread,
            8 * PAGE_U64,
            &[FileExtentInit {
                file_page: 0,
                slice: base_slice,
                share_ref: true,
                cow_on_write: true,
            }],
        )
        .unwrap();
    assert!(!mm.file_content_is_dirty(fc));

    let base = 0x0000_0000_2000_0000u64;
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            base,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
    let _ = platform.take_events();

    // Read fault on page 0 -> maps all 8 pages READ-ONLY (no WRITE) in ONE Platform::map.
    let res = mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(
        res,
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::READ,
        }
    );
    let map_events: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Map)
        .collect();
    assert_eq!(map_events.len(), 1);
    assert_eq!(map_events[0].range, GuestRange::new(va, 8 * PAGE_U64));
    assert_eq!(map_events[0].prot, Some(Prot::READ));
    assert!(!mm.file_content_is_dirty(fc));

    // Subsequent write to fault-around page 5 triggers write-fault copy-up & dirty tracking!
    let wres = mm
        .handle_fault(as_h, va + 5 * PAGE_U64, Access::WRITE)
        .unwrap();
    assert_eq!(
        wres,
        FaultResolution::CowBroken {
            page_va: va + 5 * PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE),
        }
    );
    assert!(mm.file_content_is_dirty(fc));
    mm.write_guest_u64(as_h, va + 5 * PAGE_U64, 0x9999_5555)
        .unwrap();
    // Original base extent untouched!
    assert_eq!(
        pool.read_u64(base_slice.extent, 5 * PAGE_U64).unwrap(),
        0x3333_0005
    );
    // FileContent page 5 has the new value!
    let mut buf = [0u8; 8];
    mm.read_file(fc, 5 * PAGE_U64, &mut buf).unwrap();
    assert_eq!(u64::from_le_bytes(buf), 0x9999_5555);

    pool.release_range(base_slice).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}
#[test]
fn f3_file_fault_around_map_error_releases_shared_slice_with_zero_leaks() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let inner = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(inner);
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            file_fault_around_pages: 8,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    let fc = mm
        .create_file_content_from_bytes(&thread, &[0x44u8; 8 * PAGE_SIZE])
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            as_h,
            0x0000_0000_2000_0000,
            8 * PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

    platform.set_fail_next_maps(1);
    assert!(mm.handle_fault(as_h, va, Access::READ).is_err());
    assert_eq!(mm.installed_prot(as_h, va).unwrap(), None);

    // Retry succeeds cleanly and teardown leaks zero frames.
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn f3_insert_file_content_extent_and_prefault_file_range_cow_and_sparse() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // 8-page lazy file: populate pages [0..3) and [5..7) via insert_file_content_extent,
    // leaving gaps at [3..5) and [7..8) to demand-fault through TestLazyBacking.
    let mut backing_data = vec![0u8; 8 * PAGE_SIZE];
    for p in 0..8usize {
        backing_data[p * PAGE_SIZE..(p + 1) * PAGE_SIZE].fill(0x10 + p as u8);
    }
    let backing = Arc::new(TestLazyBacking {
        data: backing_data,
        readahead_pages: 1,
        io_error_page: None,
        hole_page: None,
        cow_on_write: true,
        page_in_calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            8 * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();

    let run1 = pool.alloc_extent(3).unwrap();
    for p in 0..3u64 {
        pool.copy_to_guest(run1.extent, p * PAGE_U64, &[0x10 + p as u8; PAGE_SIZE])
            .unwrap();
    }
    mm.insert_file_content_extent(fc, 0, run1, true).unwrap();

    let run2 = pool.alloc_extent(2).unwrap();
    for p in 0..2u64 {
        pool.copy_to_guest(run2.extent, p * PAGE_U64, &[0x15 + p as u8; PAGE_SIZE])
            .unwrap();
    }
    mm.insert_file_content_extent(fc, 5, run2, true).unwrap();

    // Map MAP_PRIVATE RW and prefault.
    let va_priv = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let installed = mm.prefault_file_range(as_h, va_priv, 8 * PAGE_U64).unwrap();
    assert_eq!(installed, 5, "only the 5 resident pages should bulk-map");
    assert_eq!(
        backing.page_in_calls.load(Ordering::Relaxed),
        0,
        "prefault_file_range must never trigger lazy FileBacking::page_in"
    );

    // Resident pages are mapped READ-ONLY (CoW-safe), gaps are unmapped.
    for p in 0..8u64 {
        let va = va_priv + p * PAGE_U64;
        if p < 3 || (5..7).contains(&p) {
            assert_eq!(mm.installed_prot(as_h, va).unwrap(), Some(Prot::READ));
            assert!(platform.lookup_page(pspace, va).is_some());
        } else {
            assert_eq!(mm.installed_prot(as_h, va).unwrap(), None);
            assert!(platform.lookup_page(pspace, va).is_none());
        }
    }

    // Write to bulk-mapped private page 1 -> CoW break without mutating FileContent!
    assert_eq!(
        mm.handle_fault(as_h, va_priv + PAGE_U64, Access::WRITE)
            .unwrap(),
        FaultResolution::CowBroken {
            page_va: va_priv + PAGE_U64,
            installed_prot: Prot::READ.union(Prot::WRITE),
        }
    );
    mm.copy_out(as_h, va_priv + PAGE_U64, &[0xEEu8; 16])
        .unwrap();
    let mut fc_buf = [0u8; 16];
    mm.read_file(fc, PAGE_U64, &mut fc_buf).unwrap();
    assert_eq!(
        fc_buf, [0x11u8; 16],
        "MAP_PRIVATE CoW write must not mutate underlying FileContent"
    );

    // Missing gap page 3 still demand-faults cleanly through lazy backing!
    let mut gap_buf = [0u8; 16];
    mm.copy_in(as_h, va_priv + 3 * PAGE_U64, &mut gap_buf)
        .unwrap();
    assert_eq!(gap_buf, [0x13u8; 16]);
    assert_eq!(backing.page_in_calls.load(Ordering::Relaxed), 1);

    // MAP_SHARED RW with cow_on_write extents also installs READ-ONLY so writes copy-up + dirty!
    let va_shared = mm
        .mmap_file(
            &thread,
            as_h,
            0,
            8 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc,
            0,
        )
        .unwrap();
    let shared_installed = mm
        .prefault_file_range(as_h, va_shared, 8 * PAGE_U64)
        .unwrap();
    assert_eq!(shared_installed, 6, "5 preloaded + 1 demand-faulted page 3");
    assert_eq!(
        mm.installed_prot(as_h, va_shared).unwrap(),
        Some(Prot::READ),
        "cow_on_write MAP_SHARED must install RO so writes trigger copy-up & dirty tracking"
    );
    assert!(!mm.file_content_is_dirty(fc));
    mm.handle_fault(as_h, va_shared, Access::WRITE).unwrap();
    assert!(mm.file_content_is_dirty(fc));

    mm.destroy_address_space(&thread, as_h).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}
