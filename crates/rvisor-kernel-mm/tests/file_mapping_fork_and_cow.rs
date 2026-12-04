#![forbid(unsafe_code)]

//! Package F3 `fork_cow` with file mappings, mprotect-split coalesced CoW, truncate/regrow ABA
//! races, direct-private zero runs, and `fork_cow_with_hints` integration tests.

mod common;
mod file_mapping_common;

use core::sync::atomic::{AtomicUsize, Ordering};
use rvisor_kernel_abi::mm::{MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{Arch, Regs};
use rvisor_kernel_core::{Access, GuestRange, Platform, PlatformCaps, Prot, SpaceId};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FileBacking, ForkHints, MappingKind, MmError, MmManager, PageInOutcome,
};
use rvisor_kernel_table::held_lock_count;
use std::sync::{Arc, Barrier};
use std::thread;

use common::{GuestOp, MockPlatform, mock_host};
use file_mapping_common::{HookPlatform, PAGE_U64, run_vcpu_resolving_faults, vcpu_cfg};

#[test]
fn f3_fork_cow_preserves_map_shared_and_map_private_and_rmap_cleanup() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let parent = mm.create_address_space(&thread).unwrap();

    let fc_shared = mm
        .create_file_content_from_bytes(&thread, &[0x11u8; 2 * PAGE_SIZE])
        .unwrap();
    let fc_priv = mm
        .create_file_content_from_bytes(&thread, &[0x22u8; 2 * PAGE_SIZE])
        .unwrap();
    let fc_sparse = mm
        .create_file_content_with_size(&thread, 2 * PAGE_U64)
        .unwrap();

    let va_s = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED,
            fc_shared,
            0,
        )
        .unwrap();
    let va_p = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc_priv,
            0,
        )
        .unwrap();
    let va_sp = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc_sparse,
            0,
        )
        .unwrap();

    // Pre-fork state:
    // - fc_shared: write page 0.
    mm.write_guest_u64(parent, va_s, 0xAAAA_0001).unwrap();
    // - fc_priv: page 0 left CLEAN (read only); page 1 CoW-broken with parent private data!
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x2222_2222_2222_2222
    );
    mm.write_guest_u64(parent, va_p + PAGE_U64, 0x7777_8888_9999_AAAA)
        .unwrap();
    // - fc_sparse: explicit WRITE directly onto sparse hole -> private CoW page, fc_sparse still 0 cached pages!
    mm.handle_fault(parent, va_sp, Access::WRITE).unwrap();
    mm.write_guest_u64(parent, va_sp, 0x5EC0_5EC0_5EC0_5EC0)
        .unwrap();
    assert_eq!(mm.file_content_info(fc_sparse).unwrap().cached_pages, 0);

    // Fork parent -> child!
    let child = mm.fork_cow(&thread, parent).unwrap();

    assert_eq!(mm.file_content_rmap_entries(fc_shared).unwrap().len(), 2);
    assert_eq!(mm.file_content_rmap_entries(fc_priv).unwrap().len(), 2);
    assert_eq!(mm.file_content_rmap_entries(fc_sparse).unwrap().len(), 2);

    // 1. MAP_SHARED stays shared writable between parent and child!
    assert_eq!(mm.read_guest_u64(child, va_s).unwrap(), 0xAAAA_0001);
    mm.write_guest_u64(child, va_s + 8, 0xBBBB_0002).unwrap();
    assert_eq!(mm.read_guest_u64(parent, va_s + 8).unwrap(), 0xBBBB_0002);
    mm.write_guest_u64(parent, va_s + PAGE_U64, 0xCCCC_0003)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(child, va_s + PAGE_U64).unwrap(),
        0xCCCC_0003
    );

    // 2. MAP_PRIVATE clean page 0: both see FileContent update until one writes!
    mm.write_file(fc_priv, 0, &0x3333_3333_3333_3333u64.to_le_bytes())
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x3333_3333_3333_3333
    );
    assert_eq!(
        mm.read_guest_u64(child, va_p).unwrap(),
        0x3333_3333_3333_3333
    );
    mm.write_guest_u64(child, va_p, 0x4444_4444_4444_4444)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p).unwrap(),
        0x3333_3333_3333_3333
    );

    // 3. MAP_PRIVATE pre-fork CoW-broken page 1: child inherits parent's private bytes,
    //    parent and child are isolated from each other AND from FileContent!
    assert_eq!(
        mm.read_guest_u64(child, va_p + PAGE_U64).unwrap(),
        0x7777_8888_9999_AAAA
    );
    mm.write_guest_u64(parent, va_p + PAGE_U64, 0x1111_2222_3333_4444)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(child, va_p + PAGE_U64).unwrap(),
        0x7777_8888_9999_AAAA
    );
    mm.write_guest_u64(child, va_p + PAGE_U64, 0x5555_6666_7777_8888)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_p + PAGE_U64).unwrap(),
        0x1111_2222_3333_4444
    );

    // 4. MAP_PRIVATE pre-fork CoW-broken page over a SPARSE HOLE: child reads parent's secret!
    assert_eq!(
        mm.read_guest_u64(child, va_sp).unwrap(),
        0x5EC0_5EC0_5EC0_5EC0
    );
    assert_eq!(mm.file_content_info(fc_sparse).unwrap().cached_pages, 0);
    mm.write_guest_u64(child, va_sp, 0x9999).unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va_sp).unwrap(),
        0x5EC0_5EC0_5EC0_5EC0
    );

    // 5. Truncate reaches BOTH parent and child (even CoW-broken private pages -> SIGBUS!).
    mm.truncate_file(fc_priv, PAGE_U64).unwrap();
    assert_eq!(
        mm.handle_fault(parent, va_p + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_p + PAGE_U64))
    );
    assert_eq!(
        mm.handle_fault(child, va_p + PAGE_U64, Access::READ),
        Err(FaultError::bus_error(va_p + PAGE_U64))
    );

    // 6. Clean rmap & extent teardown.
    mm.munmap(&thread, child, va_s, 2 * PAGE_U64).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_shared).unwrap().len(), 1);
    mm.destroy_address_space(&thread, child).unwrap();
    assert_eq!(mm.file_content_rmap_entries(fc_priv).unwrap().len(), 1);
    assert_eq!(mm.file_content_rmap_entries(fc_sparse).unwrap().len(), 1);

    mm.destroy_address_space(&thread, parent).unwrap();
    for fc in [fc_shared, fc_priv, fc_sparse] {
        assert_eq!(mm.file_content_rmap_entries(fc).unwrap().len(), 0);
        mm.destroy_file_content(&thread, fc).unwrap();
    }
    assert_eq!(pool.live_frames(), 1);
}
// Audit #1 [CRITICAL]: fork_cow must preserve coalesced CoW-broken MAP_PRIVATE file runs
// across mprotect-split VMAs (splitting straddling ActiveRuns instead of dropping them).
#[test]
fn f3_audit1_fork_cow_preserves_coalesced_cow_private_across_mprotect_split_vmas() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();

    let parent = mm.create_address_space(&thread).unwrap();

    // 3-page file with distinct original page bytes (0x11, 0x22, 0x33).
    let mut orig = vec![0u8; 3 * PAGE_SIZE];
    orig[..PAGE_SIZE].fill(0x11);
    orig[PAGE_SIZE..2 * PAGE_SIZE].fill(0x22);
    orig[2 * PAGE_SIZE..3 * PAGE_SIZE].fill(0x33);
    let fc = mm.create_file_content_from_bytes(&thread, &orig).unwrap();

    // Map 2-page MAP_PRIVATE file VMA (exact reproducer from audit brief) plus a 3-page one.
    let va2 = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let va3 = mm
        .mmap_file(
            &thread,
            parent,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    // Fault both pages read-only first, then CoW-break BOTH pages in a single copy_out
    // so ActiveState holds one contiguous coalesced 2-page is_cow_private ActiveRun!
    let mut tmp2 = [0u8; 2 * PAGE_SIZE];
    mm.copy_in(parent, va2, &mut tmp2).unwrap();
    let mut mod2 = vec![0u8; 2 * PAGE_SIZE];
    mod2[..PAGE_SIZE].fill(0xAA);
    mod2[PAGE_SIZE..].fill(0xBB);
    mm.copy_out(parent, va2, &mod2).unwrap();

    // Split the 2-page VMA via mprotect(page1, PROT_READ) then mprotect(page1, PROT_READ|PROT_WRITE):
    // VmaIndex now holds 2 separate 1-page VMAs while ActiveState re-coalesces into 1 2-page ActiveRun!
    mm.mprotect(&thread, parent, va2 + PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    mm.mprotect(
        &thread,
        parent,
        va2 + PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();

    // Also test a 3-page coalesced CoW-broken run split into 3 VMAs via middle-page mprotect.
    let mut tmp3 = [0u8; 3 * PAGE_SIZE];
    mm.copy_in(parent, va3, &mut tmp3).unwrap();
    let mut mod3 = vec![0u8; 3 * PAGE_SIZE];
    mod3[..PAGE_SIZE].fill(0xC1);
    mod3[PAGE_SIZE..2 * PAGE_SIZE].fill(0xC2);
    mod3[2 * PAGE_SIZE..].fill(0xC3);
    mm.copy_out(parent, va3, &mod3).unwrap();
    mm.mprotect(&thread, parent, va3 + PAGE_U64, PAGE_U64, Prot::READ)
        .unwrap();
    mm.mprotect(
        &thread,
        parent,
        va3 + PAGE_U64,
        PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();

    // Confirm VMA splits exist before fork_cow.
    let file_vma_count = mm
        .list_vmas(parent)
        .unwrap()
        .iter()
        .filter(|v| v.kind == MappingKind::File)
        .count();
    assert_eq!(file_vma_count, 5, "expected 2 + 3 split file VMAs");

    let child = mm.fork_cow(&thread, parent).unwrap();

    // Child MUST read BOTH CoW-broken pages of va2 and ALL THREE CoW-broken pages of va3!
    let mut child_buf2 = vec![0u8; 2 * PAGE_SIZE];
    mm.copy_in(child, va2, &mut child_buf2).unwrap();
    assert!(child_buf2[..PAGE_SIZE].iter().all(|&b| b == 0xAA));
    assert!(child_buf2[PAGE_SIZE..].iter().all(|&b| b == 0xBB));

    let mut child_buf3 = vec![0u8; 3 * PAGE_SIZE];
    mm.copy_in(child, va3, &mut child_buf3).unwrap();
    assert!(child_buf3[..PAGE_SIZE].iter().all(|&b| b == 0xC1));
    assert!(
        child_buf3[PAGE_SIZE..2 * PAGE_SIZE]
            .iter()
            .all(|&b| b == 0xC2)
    );
    assert!(child_buf3[2 * PAGE_SIZE..].iter().all(|&b| b == 0xC3));

    // Further writes in child stay isolated from parent and FileContent.
    mm.copy_out(child, va2 + PAGE_U64, &[0xDD; 16]).unwrap();
    let mut parent_check = [0u8; 16];
    mm.copy_in(parent, va2 + PAGE_U64, &mut parent_check)
        .unwrap();
    assert_eq!(parent_check, [0xBB; 16]);
    let mut file_check = [0u8; 16];
    mm.read_file(fc, PAGE_U64, &mut file_check).unwrap();
    assert_eq!(file_check, [0x22; 16]);

    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1);
}

// Audit #2 [CRITICAL]: rmap must remain covered across Platform::unmap during munmap,
// MAP_FIXED, and destroy_address_space so concurrent destroy_file_content / truncate /
// write_protect never miss live hardware PTEs.
#[test]
fn f3_audit7_fork_cow_races_with_truncate_regrow_aba_and_munmap_destroy() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let base_platform = MockPlatform::new_arm64_ptrace(host);
    let platform = HookPlatform::new(Arc::clone(&base_platform));
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();

    let va_gate = 0x2000_0000u64;
    let va_file = 0x2100_0000u64;

    // Part A: 100% deterministic truncate(PAGE_SIZE) + truncate(2 * PAGE_SIZE) ABA during fork_cow!
    // `fc_gate` sits at a lower VA than `fc`, so holding `fc_gate`'s write lock pauses fork_cow
    // in Step 3 AFTER it sampled `sampled_seq = 0` and dropped `parent_active_w`, allowing the
    // racer thread to complete BOTH truncate(PAGE_SIZE) and truncate(2 * PAGE_SIZE) BEFORE
    // fork_cow visits `fc` in Step 3!
    {
        let parent = mm.create_address_space(&main_thread).unwrap();
        let fc_gate = mm
            .create_file_content_from_bytes(&main_thread, &[0x01u8; PAGE_SIZE])
            .unwrap();
        let fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x11u8; 2 * PAGE_SIZE])
            .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_gate,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc_gate,
            0,
        )
        .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_file,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();

        // Fault and CoW-break BOTH pages (0xAA on page 0, 0xBB on page 1) with writable PTEs
        // so fork_cow Step 2c calls Platform::protect while holding parent_active_w.
        mm.handle_fault(parent, va_file, Access::WRITE).unwrap();
        mm.handle_fault(parent, va_file + PAGE_U64, Access::WRITE)
            .unwrap();
        mm.copy_out(parent, va_file, &[0xAAu8; PAGE_SIZE]).unwrap();
        mm.copy_out(parent, va_file + PAGE_U64, &[0xBBu8; PAGE_SIZE])
            .unwrap();

        let hook_triggered = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        {
            let triggered = Arc::clone(&hook_triggered);
            platform.set_on_protect(Some(move |_space: SpaceId, _range: GuestRange| {
                triggered.wait();
                true
            }));
        }

        let gate_locked = Arc::new(Barrier::new(2));
        let gate_holder = {
            let mm_g = Arc::clone(&mm);
            let locked = Arc::clone(&gate_locked);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_g.quiescence().register();
                let _guard = mm_g
                    .file_content_lock()
                    .write(mm_g.file_content_table(), fc_gate)
                    .unwrap();
                locked.wait();
                rel.wait();
            })
        };
        gate_locked.wait();

        let racer = {
            let mm_r = Arc::clone(&mm);
            let trig = Arc::clone(&hook_triggered);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_r.quiescence().register();
                trig.wait();
                // Runs strictly after fork_cow sampled `sampled_seq` under parent_active_w
                // and strictly BEFORE fork_cow reaches `fc` in Step 3 (paused on `fc_gate`)!
                mm_r.truncate_file(fc, PAGE_U64).unwrap();
                mm_r.truncate_file(fc, 2 * PAGE_U64).unwrap();
                assert_eq!(mm_r.file_content_size(fc).unwrap(), 2 * PAGE_U64);
                rel.wait();
            })
        };

        let child = mm.fork_cow(&main_thread, parent).unwrap();
        racer.join().unwrap();
        gate_holder.join().unwrap();

        // Page 0 survived the partial shrink to 1 page -> child sees 0xAA!
        let mut p0 = [0u8; 16];
        mm.copy_in(child, va_file, &mut p0).unwrap();
        assert_eq!(
            p0, [0xAA; 16],
            "untouched page 0 must survive partial shrink"
        );

        // Page 1 was truncated away (even though file regrew back to 2 pages before Step 3!)
        // -> child MUST NOT see stale pre-truncate 0xBB; it faults zero bytes from regrown file!
        let mut p1 = [0xFFu8; 16];
        mm.copy_in(child, va_file + PAGE_U64, &mut p1).unwrap();
        assert_eq!(
            p1, [0x00; 16],
            "truncate(shrink)+truncate(regrow) ABA must never leak stale CoW-private page 1 into child"
        );

        mm.destroy_address_space(&main_thread, child).unwrap();
        mm.destroy_address_space(&main_thread, parent).unwrap();
        mm.destroy_file_content(&main_thread, fc_gate).unwrap();
        mm.destroy_file_content(&main_thread, fc).unwrap();
        assert_eq!(pool.live_frames(), 1);
    }

    // Part B: 100% deterministic munmap + destroy_file_content beating fork_cow Step 3!
    // Holding `fc_gate` pauses fork_cow in Step 3 after dropping `parent_active_w`, so the
    // racer unmaps `va_file` from `parent` AND destroys `fc` BEFORE fork_cow visits `fc`!
    {
        let parent = mm.create_address_space(&main_thread).unwrap();
        let fc_gate = mm
            .create_file_content_from_bytes(&main_thread, &[0x02u8; PAGE_SIZE])
            .unwrap();
        let fc = mm
            .create_file_content_from_bytes(&main_thread, &[0x99u8; PAGE_SIZE])
            .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_gate,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_FIXED,
            fc_gate,
            0,
        )
        .unwrap();
        mm.mmap_file(
            &main_thread,
            parent,
            va_file,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_FIXED,
            fc,
            0,
        )
        .unwrap();
        // Fault & CoW-break `va_file` so fork_cow Step 2c triggers `on_protect` AND carries a
        // CoW-broken slice that MUST be discarded cleanly when `fc` is found destroyed in Step 3!
        mm.handle_fault(parent, va_file, Access::WRITE).unwrap();
        mm.copy_out(parent, va_file, &[0xEEu8; PAGE_SIZE]).unwrap();

        let hook_hit = Arc::new(Barrier::new(2));
        let release_gate = Arc::new(Barrier::new(2));
        {
            let hit = Arc::clone(&hook_hit);
            platform.set_on_protect(Some(move |_space: SpaceId, _range: GuestRange| {
                hit.wait();
                true
            }));
        }

        let gate_locked = Arc::new(Barrier::new(2));
        let gate_holder = {
            let mm_g = Arc::clone(&mm);
            let locked = Arc::clone(&gate_locked);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let _t = mm_g.quiescence().register();
                let _guard = mm_g
                    .file_content_lock()
                    .write(mm_g.file_content_table(), fc_gate)
                    .unwrap();
                locked.wait();
                rel.wait();
            })
        };
        gate_locked.wait();

        let racer = {
            let mm_r = Arc::clone(&mm);
            let hit = Arc::clone(&hook_hit);
            let rel = Arc::clone(&release_gate);
            thread::spawn(move || {
                let t = mm_r.quiescence().register();
                hit.wait();
                mm_r.munmap(&t, parent, va_file, PAGE_U64).unwrap();
                mm_r.destroy_file_content(&t, fc).unwrap();
                rel.wait();
            })
        };

        let child = mm.fork_cow(&main_thread, parent).unwrap();
        racer.join().unwrap();
        gate_holder.join().unwrap();

        // Because `fc` was destroyed BEFORE Step 3 visited `va_file`, fork_cow MUST have removed
        // the dangling VMA from `child` and released the cloned CoW-broken slice!
        assert_eq!(
            mm.lookup_vma(child, va_file).unwrap(),
            None,
            "fork_cow must remove dangling file VMA when FileContent was destroyed mid-fork!"
        );
        assert_eq!(mm.backing_slice_for_page(child, va_file).unwrap(), None);
        // `va_gate` is still validly mapped in `child`.
        assert!(mm.lookup_vma(child, va_gate).unwrap().is_some());

        mm.destroy_address_space(&main_thread, child).unwrap();
        mm.destroy_address_space(&main_thread, parent).unwrap();
        mm.destroy_file_content(&main_thread, fc_gate).unwrap();
        assert_eq!(pool.live_frames(), 1);
    }
}

// Audit #8 [LOW]: create_file_content_from_extents must reject extents extending past
// valid_file_pages(size) and cleanly release any share_ref slices acquired earlier in the call.
#[test]
fn f3_direct_private_zero_run_skips_file_content_and_supports_fork_cow() {
    struct DirectPrivateZeroBacking {
        total_pages: u64,
        calls: AtomicUsize,
    }
    impl FileBacking for DirectPrivateZeroBacking {
        fn page_in(&self, file_page: u64, _pool: &ExtentPool) -> Result<PageInOutcome, MmError> {
            assert_eq!(held_lock_count(), 0);
            self.calls.fetch_add(1, Ordering::Relaxed);
            let rem = self.total_pages.saturating_sub(file_page).clamp(1, 512) as u32;
            Ok(PageInOutcome::ZeroRun {
                file_page_start: file_page,
                page_count: rem,
                direct_private: true,
            })
        }
    }

    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();

    const PAGES: u64 = 1024;
    let backing = Arc::new(DirectPrivateZeroBacking {
        total_pages: PAGES,
        calls: AtomicUsize::new(0),
    });
    let fc = mm
        .create_file_content_with_backing(
            &thread,
            PAGES * PAGE_U64,
            Arc::clone(&backing) as Arc<dyn FileBacking>,
        )
        .unwrap();
    let va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            PAGES * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();

    // Sequential read + write across all 1024 pages should coalesce via fault_around_window
    // and never populate FileContent.
    let mut word = [0u8; 8];
    for p in 0..PAGES {
        let pva = va + p * PAGE_U64;
        mm.copy_in(parent, pva, &mut word).unwrap();
        assert_eq!(word, [0u8; 8]);
    }
    assert!(
        backing.calls.load(Ordering::Relaxed) < 20,
        "expected < 20 page_in calls for {PAGES} pages, got {}",
        backing.calls.load(Ordering::Relaxed)
    );
    assert_eq!(
        mm.file_content_info(fc).unwrap().cached_pages,
        0,
        "direct_private zero runs must not populate FileContent"
    );

    // Write parent page 10, fork child, diverge both parent and child on page 10!
    mm.copy_out(parent, va + 10 * PAGE_U64, b"parent_v1")
        .unwrap();
    let child = mm.fork_cow(&thread, parent).unwrap();

    let mut check = [0u8; 9];
    mm.copy_in(child, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"parent_v1");

    mm.copy_out(child, va + 10 * PAGE_U64, b"child_v2!")
        .unwrap();
    mm.copy_out(parent, va + 10 * PAGE_U64, b"parent_v2")
        .unwrap();

    mm.copy_in(child, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"child_v2!");
    mm.copy_in(parent, va + 10 * PAGE_U64, &mut check).unwrap();
    assert_eq!(&check, b"parent_v2");

    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn f3_fork_cow_with_hints_eager_stack_and_bounded_prefault_on_native_dirty_tracking() {
    let host = mock_host();
    let _guard = host.shared_guard();
    let pool = Arc::new(ExtentPool::new());
    let caps = PlatformCaps {
        arch: rvisor_kernel_arch::ArchKind::Arm64,
        cpu_feature_masking: false,
        native_dirty_tracking: true,
        precise_fault_access: true,
        device_mapping: false,
        vcpu_thread_movable: true,
        fp_state: rvisor_kernel_arch::arm64::Arm64::DEFAULT_FP_LAYOUT,
    };
    let platform = MockPlatform::new_custom(host, caps, ARM64_LAYOUT);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();
    let parent_space = mm.platform_space(parent).unwrap();

    // 1. Anonymous stack (4 pages) and anonymous heap (4 pages), both backed and installed RW.
    let stack_base = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let heap_base = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    for i in 0..4u64 {
        mm.copy_out(parent, stack_base + i * PAGE_U64, &[0xA0 + i as u8; 8])
            .unwrap();
        mm.handle_fault(parent, stack_base + i * PAGE_U64, Access::WRITE)
            .unwrap();
        mm.copy_out(parent, heap_base + i * PAGE_U64, &[0xB0 + i as u8; 8])
            .unwrap();
        mm.handle_fault(parent, heap_base + i * PAGE_U64, Access::WRITE)
            .unwrap();
    }

    // 2. File-backed RX code VMA (2 pages) and MAP_PRIVATE RW data VMA (2 pages) with resident FileContent.
    let mut fc_bytes = vec![0u8; 4 * PAGE_SIZE];
    fc_bytes[0..8].copy_from_slice(b"CODEPG0!");
    fc_bytes[PAGE_SIZE..PAGE_SIZE + 8].copy_from_slice(b"CODEPG1!");
    fc_bytes[2 * PAGE_SIZE..2 * PAGE_SIZE + 8].copy_from_slice(b"DATAPG0!");
    fc_bytes[3 * PAGE_SIZE..3 * PAGE_SIZE + 8].copy_from_slice(b"DATAPG1!");
    let fc = mm.create_file_content(&thread).unwrap();
    mm.write_file(fc, 0, &fc_bytes).unwrap();
    let code_va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::EXEC),
            MAP_PRIVATE,
            fc,
            0,
        )
        .unwrap();
    let data_va = mm
        .mmap_file(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE,
            fc,
            2 * PAGE_U64,
        )
        .unwrap();

    // Fork with hints pointing at code_va and top of stack (page 3: stack_base + 3*PAGE_U64).
    let sp = stack_base + 4 * PAGE_U64;
    let sp_page = stack_base + 3 * PAGE_U64;
    let child = mm
        .fork_cow_with_hints(
            &thread,
            parent,
            ForkHints {
                ip: code_va + 16,
                sp,
                prefault_child: true,
            },
        )
        .unwrap();
    assert_eq!(held_lock_count(), 0);
    let child_space = mm.platform_space(child).unwrap();

    // Parent's active stack page stayed RW (zero write-protect, zero post-fork CoW fault),
    // while other stack pages and heap pages were downgraded to RO.
    assert_eq!(
        platform.lookup_page(parent_space, sp_page).unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        platform.lookup_page(parent_space, stack_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(parent_space, heap_base).unwrap().prot,
        Prot::READ
    );

    // Child's active stack page is ALREADY mapped RW (eagerly duplicated) with identical content;
    // child's other stack & heap pages are ALREADY mapped RO;
    // child's resident file-backed RX code and MAP_PRIVATE RW data are ALREADY mapped RX / RO!
    assert_eq!(
        platform.lookup_page(child_space, sp_page).unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        platform.lookup_page(child_space, stack_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(child_space, heap_base).unwrap().prot,
        Prot::READ
    );
    assert_eq!(
        platform.lookup_page(child_space, code_va).unwrap().prot,
        Prot::READ.union(Prot::EXEC)
    );
    assert_eq!(
        platform.lookup_page(child_space, data_va).unwrap().prot,
        Prot::READ,
        "MAP_PRIVATE writable file VMA must be prefaulted RO to preserve CoW"
    );

    // Run a child vCPU that reads code, reads data, reads heap, and writes sp_page with ZERO faults!
    let vcpu = platform.new_vcpu(&vcpu_cfg(1)).unwrap();
    let mut regs = Regs::default();
    platform.push_op(
        vcpu,
        GuestOp::ExecFetch {
            addr: code_va,
            len: 8,
        },
    );
    platform.push_op(vcpu, GuestOp::ReadU64(data_va));
    platform.push_op(vcpu, GuestOp::ReadU64(heap_base));
    platform.push_op(vcpu, GuestOp::WriteU64(sp_page, 0xCAFE_BABE_1234_5678));
    let faults = run_vcpu_resolving_faults(&mm, &platform, child, vcpu, &mut regs)
        .unwrap()
        .len();
    assert_eq!(
        faults, 0,
        "prefaulted child code/data/heap read + eager stack write must incur zero faults"
    );

    // Verify CoW isolation on eager stack page: parent still sees original bytes, child sees new bytes.
    let mut parent_sp_bytes = [0u8; 8];
    let mut child_sp_bytes = [0u8; 8];
    mm.copy_in(parent, sp_page, &mut parent_sp_bytes).unwrap();
    mm.copy_in(child, sp_page, &mut child_sp_bytes).unwrap();
    assert_eq!(parent_sp_bytes, [0xA3u8; 8]);
    assert_eq!(child_sp_bytes, 0xCAFE_BABE_1234_5678u64.to_le_bytes());

    // Verify CoW isolation on prefaulted MAP_PRIVATE writable file VMA: child write triggers 1 CoW fault
    // and does NOT modify parent or FileContent.
    platform.push_op(vcpu, GuestOp::WriteU64(data_va, 0xDEAD_BEEF_0000_0001));
    let data_faults = run_vcpu_resolving_faults(&mm, &platform, child, vcpu, &mut regs)
        .unwrap()
        .len();
    assert_eq!(data_faults, 1);
    let mut parent_data = [0u8; 8];
    let mut child_data = [0u8; 8];
    mm.copy_in(parent, data_va, &mut parent_data).unwrap();
    mm.copy_in(child, data_va, &mut child_data).unwrap();
    assert_eq!(&parent_data, b"DATAPG0!");
    assert_eq!(child_data, 0xDEAD_BEEF_0000_0001u64.to_le_bytes());

    platform.destroy_vcpu(vcpu).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    mm.destroy_file_content(&thread, fc).unwrap();
    assert_eq!(held_lock_count(), 0);
    assert_eq!(pool.live_frames(), 1, "only shared trampoline frame left");
}

#[test]
fn f3_fork_cow_with_hints_respects_stub_backend_and_large_process_cap() {
    let host = mock_host();
    let _guard = host.shared_guard();

    // Case A: Stub backend (`native_dirty_tracking == false`) performs zero eager prefaulting.
    {
        let pool = Arc::new(ExtentPool::new());
        let platform = MockPlatform::new_arm64_ptrace(host);
        let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
        let thread = mm.quiescence().register();
        let parent = mm.create_address_space(&thread).unwrap();
        let parent_space = mm.platform_space(parent).unwrap();

        let stack_base = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                2 * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        mm.copy_out(parent, stack_base + PAGE_U64, b"STACKPG1")
            .unwrap();
        mm.handle_fault(parent, stack_base + PAGE_U64, Access::WRITE)
            .unwrap();

        let child = mm
            .fork_cow_with_hints(
                &thread,
                parent,
                ForkHints {
                    ip: 0,
                    sp: stack_base + 2 * PAGE_U64,
                    prefault_child: true,
                },
            )
            .unwrap();
        let child_space = mm.platform_space(child).unwrap();
        assert_eq!(
            platform
                .lookup_page(parent_space, stack_base + PAGE_U64)
                .unwrap()
                .prot,
            Prot::READ,
            "stub backend must keep normal CoW downgrade on parent stack"
        );
        assert!(
            platform
                .lookup_page(child_space, stack_base + PAGE_U64)
                .is_none(),
            "stub backend must not eagerly map child pages on fork"
        );

        mm.destroy_address_space(&thread, child).unwrap();
        mm.destroy_address_space(&thread, parent).unwrap();
        assert_eq!(held_lock_count(), 0);
        assert_eq!(pool.live_frames(), 1);
    }

    // Case B: Large process (> 512 anonymous pages) on `native_dirty_tracking == true`
    // caps child anon prefaulting to ONLY the active stack page.
    {
        let pool = Arc::new(ExtentPool::new());
        let caps = PlatformCaps {
            arch: rvisor_kernel_arch::ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: true,
            precise_fault_access: true,
            device_mapping: false,
            vcpu_thread_movable: true,
            fp_state: rvisor_kernel_arch::arm64::Arm64::DEFAULT_FP_LAYOUT,
        };
        let platform = MockPlatform::new_custom(host, caps, ARM64_LAYOUT);
        let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
        let thread = mm.quiescence().register();
        let parent = mm.create_address_space(&thread).unwrap();

        let big_pages = 600u64;
        let big_va = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                big_pages * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        for p in 0..big_pages {
            mm.copy_out(parent, big_va + p * PAGE_U64, &[1u8; 8])
                .unwrap();
        }
        let stack_va = mm
            .mmap_anonymous(
                &thread,
                parent,
                0,
                2 * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        let sp_page = stack_va + PAGE_U64;
        mm.copy_out(parent, sp_page, b"BIGSTACK").unwrap();
        mm.handle_fault(parent, sp_page, Access::WRITE).unwrap();

        let child = mm
            .fork_cow_with_hints(
                &thread,
                parent,
                ForkHints {
                    ip: 0,
                    sp: stack_va + 2 * PAGE_U64,
                    prefault_child: true,
                },
            )
            .unwrap();
        let child_space = mm.platform_space(child).unwrap();
        assert_eq!(
            platform.lookup_page(child_space, sp_page).unwrap().prot,
            Prot::READ.union(Prot::WRITE),
            "large process must still prefault active stack page RW"
        );
        assert!(
            platform.lookup_page(child_space, big_va).is_none(),
            "large process (>512 anon pages) must NOT eagerly map bulk anon pages"
        );
        // Trampoline (1 page) + sp_page (1 page) = 2 mapped pages total.
        assert_eq!(platform.mapped_page_count(child_space), 2);

        mm.destroy_address_space(&thread, child).unwrap();
        mm.destroy_address_space(&thread, parent).unwrap();
        assert_eq!(held_lock_count(), 0);
        assert_eq!(pool.live_frames(), 1);
    }
}
