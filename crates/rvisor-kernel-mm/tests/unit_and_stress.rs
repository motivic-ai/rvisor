#![forbid(unsafe_code)]

//! Comprehensive unit, edge-case, and concurrency stress tests for `rvisor-kernel-mm` (R5).

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_PRIVATE, MAP_SHARED, PROT_EXEC, PROT_NONE, PROT_READ,
};
use rvisor_kernel_arch::{AddressRange, AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{Access, Exit, Platform, PlatformCaps, Prot, VcpuConfig, VcpuId};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    FaultError, FaultResolution, Madvise, MappingFlags, MappingKind, MmConfig, MmError, MmManager,
    TrampolineConfig, VdsoConfig, X86_64_SIGRETURN_TRAMPOLINE,
};
use rvisor_kernel_table::{QuiescenceDomain, TableSet};

use common::{GuestOp, MockPlatform, PlatformOpKind, mock_host};

const PAGE_U64: u64 = PAGE_SIZE as u64;

#[test]
fn generic_x86_64_layout_and_custom_trampoline_offset() {
    let host = mock_host();
    let _guard = host.shared_guard();

    // Custom x86-64 Rule H2 layout with a non-zero sigreturn_trampoline_addr offset (+0x40).
    let x86_layout = AddressSpaceLayout {
        page_size: PAGE_U64,
        low_reserved: AddressRange::new(0x0, 0x2_0000),
        user_mappable: AddressRange::new(0x2_0000, 0x7E00_0000_0000),
        vdso_reserved: AddressRange::new(0x7E00_0000_0000, 0x7E00_0002_0000),
        sigreturn_trampoline_page: 0x7E00_0001_0000,
        sigreturn_trampoline_addr: 0x7E00_0001_0040,
        stub_reserved: AddressRange::new(0x7E00_0002_0000, 0x7FFF_FFFF_0000),
        guest_max_addr: 0x7E00_0002_0000,
        default_stack_top: 0x7DFF_FF00_0000,
        default_mmap_top: 0x7DFF_0000_0000,
        default_pie_base: 0x5555_5555_0000,
    };

    let caps = PlatformCaps {
        arch: ArchKind::X86_64,
        cpu_feature_masking: false,
        native_dirty_tracking: false,
        precise_fault_access: true,
        device_mapping: false,
        vcpu_thread_movable: true,
        fp_state: rvisor_kernel_arch::x86_64::DEFAULT_FP_LAYOUT,
    };

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_custom(host, caps, x86_layout);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Verify x86-64 trampoline bytes landed at +0x40 inside sigreturn_trampoline_page!
    let mut prefix = [0xFFu8; 0x40];
    mm.copy_in(as_h, x86_layout.sigreturn_trampoline_page, &mut prefix)
        .unwrap();
    assert!(prefix.iter().all(|&b| b == 0));

    let mut code = [0u8; X86_64_SIGRETURN_TRAMPOLINE.len()];
    mm.copy_in(as_h, x86_layout.sigreturn_trampoline_addr, &mut code)
        .unwrap();
    assert_eq!(code, X86_64_SIGRETURN_TRAMPOLINE);

    // Custom low_reserved [0, 0x2_0000) rejects 0x1_0000 (which would be allowed on ARM64!).
    assert_eq!(
        mm.mmap_anonymous(
            &thread,
            as_h,
            0x1_0000,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        ),
        Err(MmError::RuleH2Violation)
    );
    // Custom vdso_reserved and stub_reserved rejected; non-fixed lands below custom default_mmap_top.
    assert_eq!(
        mm.munmap(
            &thread,
            as_h,
            x86_layout.sigreturn_trampoline_page,
            PAGE_U64
        ),
        Err(MmError::RuleH2Violation)
    );
    let mapped = mm
        .mmap_anonymous(
            &thread,
            as_h,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    assert_eq!(mapped, x86_layout.default_mmap_top - PAGE_U64);

    // Also test injected TrampolineConfig::Custom bytes.
    let q = QuiescenceDomain::new();
    let ts = TableSet::new(q);
    let custom_bytes = vec![0x90, 0x90, 0x0F, 0x05];
    let mm2 = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            trampoline: TrampolineConfig::Custom(custom_bytes.clone()),
            ..MmConfig::default()
        },
    )
    .unwrap();
    let t2 = mm2.quiescence().register();
    let as2 = mm2.create_address_space(&t2).unwrap();
    let mut got = vec![0u8; custom_bytes.len()];
    mm2.copy_in(as2, x86_layout.sigreturn_trampoline_addr, &mut got)
        .unwrap();
    assert_eq!(got, custom_bytes);

    mm2.destroy_address_space(&t2, as2).unwrap();
    drop(mm2);
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn munmap_left_right_middle_and_multi_vma_splits_reclaim_extents() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Map three contiguous 4-page VMAs backed by allocated pages.
    let base = 0x0000_0000_1000_0000u64;
    for i in 0..3u64 {
        let start = base + i * 4 * PAGE_U64;
        mm.mmap_anonymous(
            &thread,
            as_h,
            start,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap();
        for p in 0..4u64 {
            mm.write_guest_u64(as_h, start + p * PAGE_U64, (i << 8) | p)
                .unwrap();
        }
    }
    // 1 trampoline + 12 user pages live.
    assert_eq!(pool.live_frames(), 13);

    // Unmap [base + 2*PAGE, base + 10*PAGE): right-trims VMA0, deletes VMA1, left-trims VMA2!
    mm.munmap(&thread, as_h, base + 2 * PAGE_U64, 8 * PAGE_U64)
        .unwrap();
    // 8 user pages immediately reclaimed -> 1 trampoline + 4 user pages remain.
    assert_eq!(pool.live_frames(), 5);

    let vmas: Vec<_> = mm
        .list_vmas(as_h)
        .unwrap()
        .into_iter()
        .filter(|v| v.kind != MappingKind::Trampoline)
        .collect();
    assert_eq!(vmas.len(), 2);
    assert_eq!((vmas[0].start, vmas[0].end), (base, base + 2 * PAGE_U64));
    assert_eq!(
        (vmas[1].start, vmas[1].end),
        (base + 10 * PAGE_U64, base + 12 * PAGE_U64)
    );
    assert_eq!(mm.read_guest_u64(as_h, base + PAGE_U64).unwrap(), 1);
    assert_eq!(
        mm.read_guest_u64(as_h, base + 10 * PAGE_U64).unwrap(),
        (2 << 8) | 2
    );

    // Unmapping an unmapped user hole is a clean Linux no-op.
    mm.munmap(&thread, as_h, base + 3 * PAGE_U64, 2 * PAGE_U64)
        .unwrap();
    assert_eq!(pool.live_frames(), 5);

    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn mprotect_cow_never_grants_write_on_shared_extent_and_prot_none_unmaps_cleanly() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // 1. Shared CoW extent initially mapped PROT_READ, faulted in, then mprotect -> READ|WRITE.
    let orig = pool.alloc_extent(2).unwrap();
    pool.write_u64(orig.extent, 0, 0xAAAA_BBBB).unwrap();
    let base = 0x0000_0000_2000_0000u64;
    mm.map_cow_extent(&thread, as_h, base, orig, Prot::READ)
        .unwrap();
    assert_eq!(pool.page_refcount(orig.extent, 0), 2);

    // Fault page 0 read-only.
    let r1 = mm.handle_fault(as_h, base, Access::UNKNOWN).unwrap();
    assert_eq!(
        r1,
        FaultResolution::Mapped {
            page_va: base,
            installed_prot: Prot::READ
        }
    );

    // mprotect to READ|WRITE: MUST NOT grant hardware WRITE onto shared CoW extent!
    mm.mprotect(
        &thread,
        as_h,
        base,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();
    assert_eq!(mm.installed_prot(as_h, base).unwrap(), Some(Prot::READ));
    assert_eq!(platform.lookup_page(pspace, base).unwrap().prot, Prot::READ);

    // Subsequent Access::UNKNOWN fault infers write, breaks CoW, and upgrades to RW!
    let r2 = mm.handle_fault(as_h, base, Access::UNKNOWN).unwrap();
    assert_eq!(
        r2,
        FaultResolution::CowBroken {
            page_va: base,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );
    assert_eq!(pool.page_refcount(orig.extent, 0), 1);
    assert_eq!(pool.read_u64(orig.extent, 0).unwrap(), 0xAAAA_BBBB);

    // 2. PROT_NONE preserves backing bytes on re-enable, and munmap after PROT_NONE calls Platform::unmap!
    mm.write_guest_u64(as_h, base, 0xCAFE_1234).unwrap();
    mm.mprotect_abi(&thread, as_h, base, PAGE_U64, PROT_NONE)
        .unwrap();
    assert_eq!(mm.installed_prot(as_h, base).unwrap(), Some(Prot::NONE));
    assert_eq!(platform.lookup_page(pspace, base).unwrap().prot, Prot::NONE);
    assert_eq!(
        mm.handle_fault(as_h, base, Access::UNKNOWN),
        Err(FaultError::access_error(base))
    );

    // Re-enable READ -> data preserved!
    mm.mprotect_abi(&thread, as_h, base, PAGE_U64, PROT_READ)
        .unwrap();
    assert_eq!(mm.installed_prot(as_h, base).unwrap(), Some(Prot::READ));
    assert_eq!(mm.read_guest_u64(as_h, base).unwrap(), 0xCAFE_1234);

    // Set PROT_NONE again and munmap -> Platform::unmap MUST be invoked (no leaked PROT_NONE VMA).
    mm.mprotect_abi(&thread, as_h, base, PAGE_U64, PROT_NONE)
        .unwrap();
    let _ = platform.take_events();
    mm.munmap(&thread, as_h, base, PAGE_U64).unwrap();
    let events = platform.take_events();
    assert!(
        events
            .iter()
            .any(|e| e.kind == PlatformOpKind::Unmap && e.range.start == base),
        "munmap on PROT_NONE installed page MUST invoke Platform::unmap"
    );
    assert_eq!(platform.lookup_page(pspace, base), None);

    // 3. mprotect across an unmapped hole returns NotMapped atomically without mutating page 1.
    assert_eq!(
        mm.mprotect(&thread, as_h, base, 2 * PAGE_U64, Prot::READ),
        Err(MmError::NotMapped)
    );
    assert_eq!(
        mm.lookup_vma(as_h, base + PAGE_U64).unwrap().unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );

    // 4. mprotect with len == 0 on aligned user addr is a no-op; on unaligned fails EINVAL.
    mm.mprotect(&thread, as_h, base + PAGE_U64, 0, Prot::READ)
        .unwrap();
    assert_eq!(
        mm.mprotect(&thread, as_h, base + 1, 0, Prot::READ),
        Err(MmError::InvalidArgument)
    );

    pool.release_range(orig).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn brk_collision_with_mmap_and_subpage_edge_cases() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // brk before init_brk returns 0.
    assert_eq!(mm.brk(&thread, as_h, 0x50_0000).unwrap(), 0);

    let brk_start = 0x0000_0000_0050_0000u64;
    mm.init_brk(as_h, brk_start).unwrap();
    // Place an mmap obstacle 2 pages above brk_start.
    let obstacle = brk_start + 2 * PAGE_U64;
    mm.mmap_anonymous(
        &thread,
        as_h,
        obstacle,
        PAGE_U64,
        Prot::READ,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    // Growing by 2 pages up to obstacle succeeds.
    assert_eq!(mm.brk(&thread, as_h, obstacle).unwrap(), obstacle);
    // Growing into obstacle fails cleanly (returns unchanged `obstacle`).
    assert_eq!(mm.brk(&thread, as_h, obstacle + 1).unwrap(), obstacle);
    assert_eq!(
        mm.brk(&thread, as_h, obstacle + PAGE_U64).unwrap(),
        obstacle
    );
    // Sub-page shrink within page 1 keeps page 1 alive; shrink below brk_start returns unchanged.
    let mid = brk_start + PAGE_U64 + 64;
    assert_eq!(mm.brk(&thread, as_h, mid).unwrap(), mid);
    assert_eq!(mm.brk(&thread, as_h, brk_start - 1).unwrap(), mid);
    // Shrink to brk_start unmaps all brk pages.
    assert_eq!(mm.brk(&thread, as_h, brk_start).unwrap(), brk_start);
    assert_eq!(mm.lookup_vma(as_h, brk_start).unwrap(), None);

    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn elf_initial_segments_stack_map_shared_fork_and_refcount_lifecycle() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();

    // ELF .text (RX, eager) and .data + .bss (RW, lazy, non-zero init_offset).
    let text_va = 0x0000_0000_0040_0000u64;
    let text_code = [0x1F, 0x20, 0x03, 0xD5, 0x01, 0x00, 0x00, 0xD4]; // nop; svc #0
    mm.map_initial_segment(
        &thread,
        parent,
        text_va,
        PAGE_U64,
        Prot::READ.union(Prot::EXEC),
        0,
        &text_code,
        true,
    )
    .unwrap();
    assert_eq!(
        mm.installed_prot(parent, text_va).unwrap(),
        Some(Prot::READ.union(Prot::EXEC))
    );

    let data_va = 0x0000_0000_0041_0000u64;
    let init_data = [0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE];
    mm.map_initial_segment(
        &thread,
        parent,
        data_va,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        128,
        &init_data,
        false,
    )
    .unwrap();
    let mut lead = [0xFFu8; 128];
    mm.copy_in(parent, data_va, &mut lead).unwrap();
    assert!(lead.iter().all(|&b| b == 0));
    let mut got_data = [0u8; 6];
    mm.copy_in(parent, data_va + 128, &mut got_data).unwrap();
    assert_eq!(got_data, init_data);
    let mut bss = [0xFFu8; 256];
    mm.copy_in(parent, data_va + PAGE_U64, &mut bss).unwrap();
    assert!(bss.iter().all(|&b| b == 0));

    // Stack helper.
    let stack = mm
        .map_stack(&thread, parent, mm.layout().default_stack_top, 4 * PAGE_U64)
        .unwrap();
    assert_eq!(stack.start + stack.len, mm.layout().default_stack_top);
    mm.write_guest_u64(parent, stack.start + 3 * PAGE_U64, 0x1234_5678)
        .unwrap();

    // MAP_SHARED | MAP_ANONYMOUS (unbacked before fork -> materialized by fork_cow and truly shared!).
    let shared_va = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_SHARED | MAP_ANONYMOUS,
        )
        .unwrap();

    // Fault private data page 0 RW on parent before fork, then fork_cow!
    let _ = mm.handle_fault(parent, data_va, Access::UNKNOWN).unwrap();
    assert_eq!(
        mm.installed_prot(parent, data_va).unwrap(),
        Some(Prot::READ.union(Prot::WRITE))
    );

    let child = mm.fork_cow(&thread, parent).unwrap();

    // Parent's installed RW private page was downgraded to READ on fork_cow!
    assert_eq!(
        mm.installed_prot(parent, data_va).unwrap(),
        Some(Prot::READ)
    );
    assert_eq!(mm.installed_prot(child, data_va).unwrap(), None);

    // MAP_SHARED writes from parent are immediately visible in child (and vice versa).
    mm.write_guest_u64(parent, shared_va + 16, 0x7777_8888)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(child, shared_va + 16).unwrap(),
        0x7777_8888
    );
    mm.write_guest_u64(child, shared_va + 24, 0x9999_AAAA)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, shared_va + 24).unwrap(),
        0x9999_AAAA
    );

    // Page 0: Parent breaks CoW BEFORE child touches it -> child gets direct Mapped(RW) on first fault!
    let p_res = mm.handle_fault(parent, data_va, Access::UNKNOWN).unwrap();
    assert_eq!(
        p_res,
        FaultResolution::CowBroken {
            page_va: data_va,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );
    let c_read = mm.handle_fault(child, data_va, Access::UNKNOWN).unwrap();
    assert_eq!(
        c_read,
        FaultResolution::Mapped {
            page_va: data_va,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );

    // Page 1: Child reads FIRST (maps READ while refcount == 2), then parent breaks CoW
    // (dropping refcount 2 -> 1), then child writes -> FaultResolution::Upgraded via Platform::protect
    // in place without allocating a redundant copy!
    let data_p1 = data_va + PAGE_U64;
    let c_p1_read = mm.handle_fault(child, data_p1, Access::UNKNOWN).unwrap();
    assert_eq!(
        c_p1_read,
        FaultResolution::Mapped {
            page_va: data_p1,
            installed_prot: Prot::READ
        }
    );
    let c_p1_slice_before = mm.backing_slice_for_page(child, data_p1).unwrap().unwrap();
    // Parent faults with explicit Access::WRITE (breaks CoW immediately, refcount 2 -> 1).
    let p_p1_write = mm.handle_fault(parent, data_p1, Access::WRITE).unwrap();
    assert!(p_p1_write.cow_broken());
    let _ = platform.take_events();
    let c_p1_write = mm.handle_fault(child, data_p1, Access::UNKNOWN).unwrap();
    assert_eq!(
        c_p1_write,
        FaultResolution::Upgraded {
            page_va: data_p1,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );
    // Backing extent was reused in place (same ExtentId!) and upgraded via Platform::protect.
    assert_eq!(
        mm.backing_slice_for_page(child, data_p1).unwrap().unwrap(),
        c_p1_slice_before
    );
    let upg_events = platform.take_events();
    assert_eq!(upg_events.len(), 1);
    assert_eq!(upg_events[0].kind, PlatformOpKind::Protect);

    // Test CLONE_VM refcounting: inc_ref -> 2, first dec_ref returns false, second destroys!
    assert_eq!(mm.refcount(child), Some(1));
    assert_eq!(mm.inc_ref(child).unwrap(), 2);
    assert!(!mm.dec_ref(&thread, child).unwrap());
    assert_eq!(mm.refcount(child), Some(1));
    assert!(mm.dec_ref(&thread, child).unwrap());
    assert_eq!(mm.refcount(child), None);
    assert_eq!(mm.current_brk(child), Err(MmError::InvalidAddressSpace));

    mm.destroy_address_space(&thread, parent).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn cross_vma_copies_zero_user_and_flag_validation() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Invalid flag / prot / len checks + Errno mapping.
    assert_eq!(
        mm.mmap_anonymous_abi(&thread, as_h, 0, 0, PROT_READ, MAP_PRIVATE | MAP_ANONYMOUS)
            .unwrap_err()
            .to_errno(),
        Errno::EINVAL
    );
    assert_eq!(
        mm.mmap_anonymous_abi(&thread, as_h, 0, PAGE_U64, PROT_READ, MAP_ANONYMOUS),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        mm.mmap_anonymous_abi(
            &thread,
            as_h,
            0,
            PAGE_U64,
            PROT_READ,
            MAP_PRIVATE | MAP_SHARED | MAP_ANONYMOUS
        ),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        mm.mmap_anonymous_abi(&thread, as_h, 0, PAGE_U64, PROT_READ, MAP_PRIVATE),
        Err(MmError::Unsupported)
    );
    assert_eq!(
        mm.mmap_anonymous_abi(
            &thread,
            as_h,
            0,
            PAGE_U64,
            0x8000,
            MAP_PRIVATE | MAP_ANONYMOUS
        ),
        Err(MmError::InvalidArgument)
    );

    // Three adjacent VMAs: [base, +2p) RW, [+2p, +4p) RW, [+4p, +5p) RO.
    let base = 0x0000_0000_1800_0000u64;
    mm.mmap_anonymous(
        &thread,
        as_h,
        base,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.mmap_anonymous(
        &thread,
        as_h,
        base + 2 * PAGE_U64,
        2 * PAGE_U64,
        Prot::READ.union(Prot::WRITE),
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.mmap_anonymous(
        &thread,
        as_h,
        base + 4 * PAGE_U64,
        PAGE_U64,
        Prot::READ,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();

    // Cross-VMA unaligned copy_out + copy_in spanning 4 pages (VMA0 + VMA1).
    let off = 37u64;
    let payload: Vec<u8> = (0..12_345).map(|i| ((i * 31 + 17) & 0xFF) as u8).collect();
    mm.copy_out(as_h, base + off, &payload).unwrap();
    let mut got = vec![0u8; payload.len()];
    mm.copy_in(as_h, base + off, &mut got).unwrap();
    assert_eq!(got, payload);

    // Fork so pages become shared, then zero_user across pages 1..=2 -> breaks CoW & marks dirty!
    let child = mm.fork_cow(&thread, as_h).unwrap();
    let _ = pool.drain_dirty();
    mm.zero_user(as_h, base + PAGE_U64 + 100, PAGE_SIZE + 500)
        .unwrap();
    let dirty = pool.drain_dirty();
    assert!(dirty.len() >= 2, "zero_user must mark written pages dirty");

    // Verify parent bytes are zeroed while child still holds original payload bytes!
    let mut p_check = vec![0xFFu8; PAGE_SIZE + 500];
    mm.copy_in(as_h, base + PAGE_U64 + 100, &mut p_check)
        .unwrap();
    assert!(p_check.iter().all(|&b| b == 0));

    let mut c_check = vec![0u8; payload.len()];
    mm.copy_in(child, base + off, &mut c_check).unwrap();
    assert_eq!(c_check, payload);

    // Cross-VMA copy_out crossing from RW VMA1 into RO VMA2 fails with exact partial `copied` count.
    let err = mm
        .copy_out(as_h, base + 4 * PAGE_U64 - 16, &[0xCC; 32])
        .unwrap_err();
    assert_eq!(
        err,
        MmError::Fault {
            addr: base + 4 * PAGE_U64,
            copied: 16
        }
    );
    assert_eq!(err.to_errno(), Errno::EFAULT);

    // Overflow guest address fails cleanly with Fault.
    assert!(matches!(
        mm.copy_in(as_h, u64::MAX - 4, &mut [0u8; 16]),
        Err(MmError::Fault { .. })
    ));
    assert!(matches!(
        mm.zero_user(as_h, u64::MAX - 4, 16),
        Err(MmError::Fault { .. })
    ));

    // Hint placement: free hint honored; occupied or reserved hint falls back to top-down.
    let hint = 0x0000_0000_2200_0000u64;
    assert_eq!(
        mm.mmap_anonymous(
            &thread,
            as_h,
            hint,
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap(),
        hint
    );
    let fallback = mm
        .mmap_anonymous(
            &thread,
            as_h,
            hint, // occupied -> falls back to top-down
            PAGE_U64,
            Prot::READ,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    assert_ne!(fallback, hint);
    assert!(mm.layout().is_user_mappable(fallback, PAGE_U64));

    let res_fallback = mm
        .mmap_anonymous_abi(
            &thread,
            as_h,
            0x1000, // inside low_reserved without MAP_FIXED -> ignored, valid top-down address returned
            PAGE_U64,
            PROT_READ | PROT_EXEC,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    assert!(mm.layout().is_user_mappable(res_fallback, PAGE_U64));

    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn stress_concurrent_mmap_munmap_mprotect_fault_and_copy_vs_fork() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap());
    let main_thread = mm.quiescence().register();
    let parent = mm.create_address_space(&main_thread).unwrap();

    // Two 4-page race regions for copy_out vs fork_cow stress.
    let reg_a = mm
        .mmap_anonymous(
            &main_thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let reg_b = mm
        .mmap_anonymous(
            &main_thread,
            parent,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.copy_out(parent, reg_a, &vec![1u8; 4 * PAGE_SIZE])
        .unwrap();
    mm.copy_out(parent, reg_b, &vec![1u8; 4 * PAGE_SIZE])
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let total_forks = Arc::new(AtomicUsize::new(0));

    // Spawn 2 writers on reg_a and reg_b.
    let mut handles = Vec::new();
    for reg in [reg_a, reg_b] {
        let mm_c = Arc::clone(&mm);
        let stop_c = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut gen_b = 2u8;
            let mut buf = vec![0u8; 4 * PAGE_SIZE];
            while !stop_c.load(Ordering::Relaxed) {
                buf.fill(gen_b);
                mm_c.copy_out(parent, reg, &buf).unwrap();
                gen_b = gen_b.wrapping_add(1).max(1);
            }
        }));
    }

    // Spawn 2 concurrent copy_in readers.
    for reg in [reg_a, reg_b] {
        let mm_c = Arc::clone(&mm);
        let stop_c = Arc::clone(&stop);
        handles.push(thread::spawn(move || {
            let mut buf = vec![0u8; 4 * PAGE_SIZE];
            while !stop_c.load(Ordering::Relaxed) {
                mm_c.copy_in(parent, reg, &mut buf).unwrap();
            }
        }));
    }

    // Spawn 2 threads churning disjoint mmap / fault / mprotect / munmap on the SAME AddressSpace!
    for tid in 0..2u64 {
        let mm_c = Arc::clone(&mm);
        let stop_c = Arc::clone(&stop);
        let base_va = 0x0000_0000_6000_0000u64 + tid * 0x0100_0000;
        handles.push(thread::spawn(move || {
            let t = mm_c.quiescence().register();
            let mut iter = 0u64;
            while !stop_c.load(Ordering::Relaxed) && iter < 60 {
                let va = base_va + (iter % 4) * 4 * PAGE_U64;
                mm_c.mmap_anonymous(
                    &t,
                    parent,
                    va,
                    3 * PAGE_U64,
                    Prot::READ.union(Prot::WRITE),
                    MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
                )
                .unwrap();
                let _ = mm_c.handle_fault(parent, va + PAGE_U64, Access::UNKNOWN);
                mm_c.mprotect(&t, parent, va + PAGE_U64, PAGE_U64, Prot::READ)
                    .unwrap();
                mm_c.munmap(&t, parent, va, 3 * PAGE_U64).unwrap();
                iter += 1;
            }
        }));
    }

    // Spawn 2 forker threads asserting every forked child is consistent and never mutated post-fork!
    let mut forker_handles = Vec::new();
    for _ in 0..2 {
        let mm_c = Arc::clone(&mm);
        let total_c = Arc::clone(&total_forks);
        forker_handles.push(thread::spawn(move || {
            let t = mm_c.quiescence().register();
            let mut a1 = vec![0u8; 4 * PAGE_SIZE];
            let mut a2 = vec![0u8; 4 * PAGE_SIZE];
            let mut b1 = vec![0u8; 4 * PAGE_SIZE];
            let mut b2 = vec![0u8; 4 * PAGE_SIZE];
            for _ in 0..25 {
                let child = mm_c.fork_cow(&t, parent).unwrap();
                mm_c.copy_in(child, reg_a, &mut a1).unwrap();
                mm_c.copy_in(child, reg_b, &mut b1).unwrap();
                let fa = a1[0];
                let fb = b1[0];
                assert!(a1.iter().all(|&x| x == fa), "torn reg_a observed in child");
                assert!(b1.iter().all(|&x| x == fb), "torn reg_b observed in child");
                thread::yield_now();
                mm_c.copy_in(child, reg_a, &mut a2).unwrap();
                mm_c.copy_in(child, reg_b, &mut b2).unwrap();
                assert_eq!(a1, a2, "child reg_a mutated after fork_cow returned!");
                assert_eq!(b1, b2, "child reg_b mutated after fork_cow returned!");
                mm_c.destroy_address_space(&t, child).unwrap();
                total_c.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }

    for fh in forker_handles {
        fh.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for h in handles {
        h.join().unwrap();
    }
    assert_eq!(total_forks.load(Ordering::Relaxed), 50);

    mm.destroy_address_space(&main_thread, parent).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn zero_leaked_host_regions_after_drop_and_teardown() {
    let host = mock_host();
    let _exclusive = host.exclusive_guard();
    assert_eq!(host.live_region_count(), 0);

    {
        let pool = Arc::new(ExtentPool::new());
        let platform = MockPlatform::new_arm64_ptrace(host);
        let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
        let thread = mm.quiescence().register();

        let as1 = mm.create_address_space(&thread).unwrap();
        mm.init_brk(as1, 0x0040_0000).unwrap();
        mm.brk(&thread, as1, 0x0040_4000).unwrap();
        mm.write_guest_u64(as1, 0x0040_0000, 0x1111).unwrap();
        let va = mm
            .mmap_anonymous(
                &thread,
                as1,
                0,
                4 * PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS,
            )
            .unwrap();
        mm.copy_out(as1, va, &[0xAB; 2 * PAGE_SIZE]).unwrap();

        // Fork and intentionally leave as2 un-destroyed to verify MmManager::drop cleans it up!
        let as2 = mm.fork_cow(&thread, as1).unwrap();
        let pspace2 = mm.platform_space(as2).unwrap();
        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                cpu_features: Default::default(),
            })
            .unwrap();
        platform.push_op(vcpu, GuestOp::WriteU64(va, 0x2222));
        let mut regs = Regs::default();
        assert_eq!(
            platform.run(vcpu, pspace2, &mut regs).unwrap(),
            Exit::Fault {
                addr: va,
                access: Access::UNKNOWN
            }
        );
        mm.handle_fault(as2, va, Access::UNKNOWN).unwrap();
        mm.handle_fault(as2, va, Access::UNKNOWN).unwrap();
        assert_eq!(
            platform.run(vcpu, pspace2, &mut regs).unwrap(),
            Exit::Syscall
        );

        mm.destroy_address_space(&thread, as1).unwrap();
        // Drop mm while as2 is still live; Drop must release all extents & tables cleanly!
        drop(mm);
        assert_eq!(pool.live_frames(), 0);
        assert_eq!(pool.live_regions(), 0);
    }

    assert_eq!(
        host.live_region_count(),
        0,
        "MmManager + ExtentPool + Tables must leak zero HostRegions on teardown"
    );
}

#[test]
fn cow_break_on_prot_none_installed_shared_page_unmaps_stale_backing() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // Map a shared CoW page with READ|WRITE, fault it READ so Platform has a mapping,
    // then mprotect to PROT_NONE -> Platform holds a PROT_NONE mapping to the shared extent,
    // then mprotect to WRITE-only (safe_installed_prot strips WRITE -> remains Some(Prot::NONE)).
    let orig = pool.alloc_extent(1).unwrap();
    pool.write_u64(orig.extent, 0, 0x1111_2222_3333_4444)
        .unwrap();
    let va = 0x0000_0000_6100_0000u64;
    mm.map_cow_extent(&thread, as_h, va, orig, Prot::READ.union(Prot::WRITE))
        .unwrap();
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    mm.mprotect(&thread, as_h, va, PAGE_U64, Prot::NONE)
        .unwrap();
    mm.mprotect(&thread, as_h, va, PAGE_U64, Prot::WRITE)
        .unwrap();
    assert_eq!(mm.installed_prot(as_h, va).unwrap(), Some(Prot::NONE));

    // copy_out breaks CoW onto a fresh private extent. Platform MUST NOT retain a stale
    // PROT_NONE mapping pointing at the old shared extent!
    mm.copy_out(as_h, va, &0xAAAA_BBBB_CCCC_DDDDu64.to_le_bytes())
        .unwrap();
    assert_eq!(mm.installed_prot(as_h, va).unwrap(), None);
    assert!(platform.lookup_page(pspace, va).is_none());

    // Original shared extent is untouched; remapping READ|WRITE and reading returns the new bytes!
    assert_eq!(
        pool.read_u64(orig.extent, 0).unwrap(),
        0x1111_2222_3333_4444
    );
    mm.mprotect(&thread, as_h, va, PAGE_U64, Prot::READ.union(Prot::WRITE))
        .unwrap();
    mm.handle_fault(as_h, va, Access::READ).unwrap();
    assert_eq!(mm.read_guest_u64(as_h, va).unwrap(), 0xAAAA_BBBB_CCCC_DDDD);

    pool.release_range(orig).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

/// The kernel never writes in place into an executable page the platform still maps
/// without write: after a fork write-protects such a page and the sharing ends,
/// `copy_out` and `zero_user` upgrade the mapping first. A platform may show the guest
/// its own copy of an executable page it maps without write (x86-64 syscall-site
/// patching). Non-executable pages are still written in place.
#[test]
fn copy_out_upgrades_unshared_write_protected_pages_before_writing_in_place() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(parent).unwrap();
    let rwx = Prot::READ.union(Prot::WRITE).union(Prot::EXEC);
    let rx = Prot::READ.union(Prot::EXEC);
    let rw = Prot::READ.union(Prot::WRITE);
    let base = 0x0000_0000_3000_0000u64;
    let page = |i: u64| base + i * PAGE_U64;
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    mm.mmap_anonymous(&thread, parent, base, 3 * PAGE_U64, rwx, flags)
        .unwrap();
    let data = page(3);
    mm.mmap_anonymous(&thread, parent, data, PAGE_U64, rw, flags)
        .unwrap();
    mm.write_guest_u64(parent, data, 0x11).unwrap();
    mm.write_guest_u64(parent, page(0) + 16, 0x4444).unwrap();
    for i in 0..3 {
        mm.write_guest_u64(parent, page(i), 0x11).unwrap();
        assert_eq!(mm.installed_prot(parent, page(i)).unwrap(), Some(rwx));
    }

    let child = mm.fork_cow(&thread, parent).unwrap();
    // The child breaks the sharing of page 2 only; then it goes away.
    mm.write_guest_u64(child, page(2), 0x22).unwrap();
    for i in 0..3 {
        assert_eq!(mm.installed_prot(parent, page(i)).unwrap(), Some(rx));
    }

    // Page 1 is still shared, page 2 is unshared and write-protected: one write over both.
    mm.copy_out(parent, page(2) - 4, &[0x42; 8]).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    assert_eq!(mm.installed_prot(parent, page(0)).unwrap(), Some(rx));
    let _ = platform.take_events();
    mm.zero_user(parent, page(0) + 16, 8).unwrap();
    let events = platform.take_events();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].kind, PlatformOpKind::Protect);
    mm.write_guest_u64(parent, page(0) + 8, 0x4343).unwrap();

    for i in 0..3 {
        assert_eq!(mm.installed_prot(parent, page(i)).unwrap(), Some(rwx));
        assert_eq!(platform.lookup_page(pspace, page(i)).unwrap().prot, rwx);
    }
    assert_eq!(mm.read_guest_u64(parent, page(0)).unwrap(), 0x11);
    assert_eq!(mm.read_guest_u64(parent, page(0) + 8).unwrap(), 0x4343);
    assert_eq!(mm.read_guest_u64(parent, page(0) + 16).unwrap(), 0);
    assert_eq!(
        mm.read_guest_u64(parent, page(2) - 4).unwrap(),
        0x4242_4242_4242_4242
    );

    let _ = platform.take_events();
    mm.write_guest_u64(parent, data, 0x55).unwrap();
    assert!(platform.take_events().is_empty());
    assert_eq!(mm.installed_prot(parent, data).unwrap(), Some(Prot::READ));
    assert_eq!(mm.read_guest_u64(parent, data).unwrap(), 0x55);

    // A MAP_SHARED executable page another space maps write-protected: a kernel write
    // from a space that has not installed it maps it writable first.
    let shared = page(5);
    mm.mmap_anonymous(
        &thread,
        parent,
        shared,
        PAGE_U64,
        rwx,
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.write_guest_u64(parent, shared, 0x66).unwrap();
    let child = mm.fork_cow(&thread, parent).unwrap();
    mm.write_protect_address_space(parent).unwrap();
    assert_eq!(mm.installed_prot(parent, shared).unwrap(), Some(rx));
    assert_eq!(mm.installed_prot(child, shared).unwrap(), None);
    mm.write_guest_u64(child, shared, 0x77).unwrap();
    assert_eq!(mm.installed_prot(child, shared).unwrap(), Some(rwx));
    let cspace = mm.platform_space(child).unwrap();
    assert_eq!(platform.lookup_page(cspace, shared).unwrap().prot, rwx);
    assert_eq!(mm.read_guest_u64(parent, shared).unwrap(), 0x77);
    mm.destroy_address_space(&thread, child).unwrap();

    mm.destroy_address_space(&thread, parent).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn vdso_pages_map_into_every_address_space_and_fork_and_release_cleanly() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let layout = rvisor_kernel_arch::arm64::ARM64_LAYOUT;
    let guard_va = layout.vdso_guard_page().expect("vdso guard page");
    let vvar_va = layout.vvar_page().expect("vvar page");
    let vdso_va = layout.vdso_page().expect("vdso page");
    let reserved_tail_va = layout.sigreturn_trampoline_page + 4 * PAGE_U64;
    let image = vec![0x7F, b'E', b'L', b'F', 2, 1, 1];
    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let config = |vvar_va, vdso_va| MmConfig {
        vdso: Some(VdsoConfig {
            vvar_va,
            vdso_va,
            image: image.clone(),
        }),
        ..MmConfig::default()
    };
    let new_mm = |cfg| {
        MmManager::new(
            &TableSet::new(QuiescenceDomain::new()),
            Arc::clone(&pool),
            Arc::clone(&platform),
            cfg,
        )
    };

    // Rejected placements: guard page, trampoline, unmapped reserved tail (Page 4+),
    // user_mappable, swapped slots, or both pages equal.
    for (a, b) in [
        (guard_va, vdso_va),
        (vvar_va, guard_va),
        (layout.sigreturn_trampoline_page, vdso_va),
        (vvar_va, layout.sigreturn_trampoline_page),
        (reserved_tail_va, vdso_va),
        (vvar_va, reserved_tail_va),
        (0x0040_0000, vdso_va),
        (vvar_va, 0x0040_0000),
        (vdso_va, vvar_va),
        (vdso_va, vdso_va),
    ] {
        assert!(
            matches!(new_mm(config(a, b)), Err(MmError::InvalidLayout)),
            "expected InvalidLayout for vvar={a:#x}, vdso={b:#x}"
        );
    }
    assert_eq!(pool.live_frames(), 0);

    let mm = new_mm(config(vvar_va, vdso_va)).unwrap();
    assert_eq!(mm.vdso_base(), Some(vdso_va));
    let vvar = mm.vvar_slice().expect("vvar slice");
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();

    let vma = |as_h, va| mm.lookup_vma(as_h, va).unwrap().expect("kernel page vma");
    assert_eq!(vma(parent, vvar_va).kind, MappingKind::Vvar);
    assert_eq!(vma(parent, vvar_va).prot, Prot::READ);
    assert_eq!(vma(parent, vdso_va).kind, MappingKind::Vdso);
    assert_eq!(vma(parent, vdso_va).prot, Prot::READ.union(Prot::EXEC));
    let mut got = vec![0u8; image.len()];
    mm.copy_in(parent, vdso_va, &mut got).unwrap();
    assert_eq!(got, image);

    // Guests can neither unmap nor reprotect the pages.
    assert!(mm.munmap(&thread, parent, vvar_va, PAGE_U64).is_err());
    assert!(
        mm.mprotect(
            &thread,
            parent,
            vvar_va,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE)
        )
        .is_err()
    );

    // The warden's writes to the shared vvar extent are visible in every space, forks included.
    pool.write_u64(vvar.extent, 8, 0x1234_5678).unwrap();
    let child = mm.fork_cow(&thread, parent).unwrap();
    let other = mm.create_address_space(&thread).unwrap();
    for as_h in [parent, child, other] {
        assert_eq!(vma(as_h, vdso_va).kind, MappingKind::Vdso);
        assert_eq!(mm.read_guest_u64(as_h, vvar_va + 8).unwrap(), 0x1234_5678);
    }
    assert_eq!(pool.page_refcount(vvar.extent, 0), 4); // manager + 3 spaces

    for as_h in [parent, child, other] {
        mm.destroy_address_space(&thread, as_h).unwrap();
    }
    assert_eq!(pool.page_refcount(vvar.extent, 0), 1);
    drop(thread);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn demand_zero_fault_around_window_growth_bounds_dirty_and_fork_cow() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let rw = Prot::READ.union(Prot::WRITE);
    let flags = MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED;
    let base = 0x0000_0000_2000_0000u64;
    let page = |i: u64| base + i * PAGE_U64;
    mm.mmap_anonymous(&thread, as_h, base, 4096 * PAGE_U64, rw, flags)
        .unwrap();
    let backed = |i: u64| mm.backing_slice_for_page(as_h, page(i)).unwrap().is_some();
    let _ = platform.take_events();

    // An isolated fault backs and installs the aligned 16-page window in one map.
    mm.handle_fault(as_h, page(100) + 8, Access::WRITE).unwrap();
    assert!((96..112).all(backed));
    assert!(!backed(95) && !backed(112));
    let events = platform.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, PlatformOpKind::Map);
    assert_eq!(
        (events[0].range.start, events[0].range.len),
        (page(96), 16 * PAGE_U64)
    );
    // Untouched neighbours are installed writable, so they must count as dirty.
    assert_eq!(mm.installed_prot(as_h, page(111)).unwrap(), Some(rw));
    let neighbour = mm.backing_slice_for_page(as_h, page(111)).unwrap().unwrap();
    assert!(pool.is_page_dirty(neighbour.extent, neighbour.start_page));

    // Faults at the edge of contiguous backing extend it by its length.
    mm.handle_fault(as_h, page(112), Access::WRITE).unwrap();
    assert!(backed(127) && !backed(128));
    mm.handle_fault(as_h, page(128), Access::WRITE).unwrap();
    assert!(backed(159) && !backed(160));
    mm.handle_fault(as_h, page(95), Access::WRITE).unwrap();
    assert!(backed(32) && !backed(31));
    // A non-adjacent fault takes its aligned window, clipped at existing backing.
    mm.handle_fault(as_h, page(20), Access::READ).unwrap();
    assert!((16..32).all(backed) && !backed(15));
    // Growth is capped at `fault_around_max_pages` (512).
    mm.handle_fault(as_h, page(160), Access::WRITE).unwrap();
    assert!(backed(303) && !backed(304));
    mm.handle_fault(as_h, page(304), Access::WRITE).unwrap();
    mm.handle_fault(as_h, page(592), Access::WRITE).unwrap();
    assert!(backed(1103) && !backed(1104));
    assert_eq!(pool.live_frames(), 1 + (1104 - 16) as usize);

    // Windows never cross the VMA.
    let small = 0x0000_0000_3000_0000u64;
    mm.mmap_anonymous(&thread, as_h, small, 3 * PAGE_U64, rw, flags)
        .unwrap();
    let before = pool.live_frames();
    mm.handle_fault(as_h, small + PAGE_U64, Access::WRITE)
        .unwrap();
    assert_eq!(pool.live_frames(), before + 3);

    // Fork shares fault-around pages copy-on-write like any other backed page.
    mm.write_guest_u64(as_h, page(100), 0xABCD).unwrap();
    let child = mm.fork_cow(&thread, as_h).unwrap();
    mm.write_guest_u64(child, page(101), 0x1234).unwrap();
    assert_eq!(mm.read_guest_u64(child, page(100)).unwrap(), 0xABCD);
    assert_eq!(mm.read_guest_u64(as_h, page(101)).unwrap(), 0);
    mm.destroy_address_space(&thread, child).unwrap();

    // munmap issues one Platform::unmap per contiguous installed span.
    let _ = platform.take_events();
    mm.munmap(&thread, as_h, base, 4096 * PAGE_U64).unwrap();
    let unmaps: Vec<_> = platform
        .take_events()
        .into_iter()
        .filter(|e| e.kind == PlatformOpKind::Unmap)
        .collect();
    assert_eq!(unmaps.len(), 1);
    assert_eq!(
        (unmaps[0].range.start, unmaps[0].range.len),
        (page(16), (1104 - 16) * PAGE_U64)
    );

    // `fault_around_pages = 1` restores strict one-page demand faults.
    let ts = TableSet::new(QuiescenceDomain::new());
    let mm1 = MmManager::new(
        &ts,
        Arc::clone(&pool),
        Arc::clone(&platform),
        MmConfig {
            fault_around_pages: 1,
            fault_around_max_pages: 1,
            ..MmConfig::default()
        },
    )
    .unwrap();
    let t1 = mm1.quiescence().register();
    let as1 = mm1.create_address_space(&t1).unwrap();
    mm1.mmap_anonymous(&t1, as1, base, 64 * PAGE_U64, rw, flags)
        .unwrap();
    let before = pool.live_frames();
    mm1.handle_fault(as1, page(10), Access::WRITE).unwrap();
    mm1.handle_fault(as1, page(11), Access::WRITE).unwrap();
    assert_eq!(pool.live_frames(), before + 2);
    mm1.destroy_address_space(&t1, as1).unwrap();
    drop(mm1);

    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn prot_write_only_readable_anonymous_cow_and_mprotect() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();

    // 1. Anonymous PROT_WRITE-only VMA preserves Prot::WRITE (no Prot::READ bit) in VmaEntry,
    // yet allows guest read faults and copy_in without faulting forever on Prot::NONE.
    let va = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            2 * PAGE_U64,
            Prot::WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let vma = mm.lookup_vma(parent, va).unwrap().unwrap();
    assert_eq!(vma.prot, Prot::WRITE);
    assert!(!vma.prot.read() && vma.prot.write());

    assert_eq!(
        mm.handle_fault(parent, va, Access::READ).unwrap(),
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::WRITE,
        }
    );
    // Re-entering with Access::READ must be AlreadyMapped (no infinite fault loop).
    assert_eq!(
        mm.handle_fault(parent, va, Access::READ).unwrap(),
        FaultResolution::AlreadyMapped {
            page_va: va,
            installed_prot: Prot::WRITE,
        }
    );
    mm.write_guest_u64(parent, va, 0xCAFE_BABE_1234_5678)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(parent, va).unwrap(),
        0xCAFE_BABE_1234_5678
    );
    let mut buf = [0u8; 8];
    mm.copy_in(parent, va, &mut buf).unwrap();
    assert_eq!(u64::from_le_bytes(buf), 0xCAFE_BABE_1234_5678);

    // 2. After fork_cow, parent's PROT_WRITE-only page is write-protected to Prot::NONE and
    // child's is unmapped. A READ fault on either must break CoW and install Prot::WRITE.
    let child = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(mm.installed_prot(parent, va).unwrap(), Some(Prot::NONE));
    assert_eq!(mm.installed_prot(child, va).unwrap(), None);

    assert_eq!(
        mm.handle_fault(parent, va, Access::READ).unwrap(),
        FaultResolution::CowBroken {
            page_va: va,
            installed_prot: Prot::WRITE,
        }
    );
    assert_eq!(
        mm.handle_fault(child, va, Access::READ).unwrap(),
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::WRITE,
        }
    );
    assert_eq!(mm.read_guest_u64(child, va).unwrap(), 0xCAFE_BABE_1234_5678);

    // 3. mprotect(PROT_READ|PROT_WRITE -> PROT_WRITE) on a shared CoW page drops installed_prot
    // to Prot::NONE; a subsequent READ fault must break CoW to Prot::WRITE without looping.
    let va2 = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.write_guest_u64(parent, va2, 0xDEAD_BEEF_0000_0042)
        .unwrap();
    let child2 = mm.fork_cow(&thread, parent).unwrap();
    mm.mprotect(&thread, parent, va2, PAGE_U64, Prot::WRITE)
        .unwrap();
    assert_eq!(mm.installed_prot(parent, va2).unwrap(), Some(Prot::NONE));
    assert_eq!(
        mm.handle_fault(parent, va2, Access::READ).unwrap(),
        FaultResolution::CowBroken {
            page_va: va2,
            installed_prot: Prot::WRITE,
        }
    );
    assert_eq!(
        mm.read_guest_u64(parent, va2).unwrap(),
        0xDEAD_BEEF_0000_0042
    );

    // 4. PROT_WRITE|PROT_EXEC (`-wx`) on a shared CoW page: after fork_cow, installed_prot
    // drops to Prot::EXEC (`--x`); an Access::EXEC stays shared, while an Access::READ must
    // break CoW and upgrade to PROT_WRITE|PROT_EXEC instead of faulting with SIGSEGV.
    let wx = Prot::WRITE.union(Prot::EXEC);
    let va3 = mm
        .mmap_anonymous(
            &thread,
            parent,
            0,
            PAGE_U64,
            wx,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.write_guest_u64(parent, va3, 0x1357_2468_ABCD_EF01)
        .unwrap();
    let child3 = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(mm.installed_prot(parent, va3).unwrap(), Some(Prot::EXEC));
    assert_eq!(
        mm.handle_fault(parent, va3, Access::EXEC).unwrap(),
        FaultResolution::AlreadyMapped {
            page_va: va3,
            installed_prot: Prot::EXEC,
        }
    );
    assert_eq!(
        mm.handle_fault(parent, va3, Access::READ).unwrap(),
        FaultResolution::CowBroken {
            page_va: va3,
            installed_prot: wx,
        }
    );
    assert_eq!(
        mm.handle_fault(child3, va3, Access::READ).unwrap(),
        FaultResolution::Mapped {
            page_va: va3,
            installed_prot: wx,
        }
    );
    assert_eq!(
        mm.read_guest_u64(child3, va3).unwrap(),
        0x1357_2468_ABCD_EF01
    );

    mm.destroy_address_space(&thread, child3).unwrap();
    mm.destroy_address_space(&thread, child2).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn madvise_dontfork_and_dofork_split_fork_cow_and_errors() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform)).unwrap();
    let thread = mm.quiescence().register();
    let parent = mm.create_address_space(&thread).unwrap();
    let rw = Prot::READ.union(Prot::WRITE);

    let base = 0x0000_0000_3000_0000u64;
    mm.mmap_anonymous(
        &thread,
        parent,
        base,
        3 * PAGE_U64,
        rw,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.write_guest_u64(parent, base, 0x1111_1111_1111_1111)
        .unwrap();
    mm.write_guest_u64(parent, base + PAGE_U64, 0x2222_2222_2222_2222)
        .unwrap();
    mm.write_guest_u64(parent, base + 2 * PAGE_U64, 0x3333_3333_3333_3333)
        .unwrap();

    // Also map a MAP_SHARED anonymous VMA and mark it whole-VMA DONTFORK.
    let shared_base = base + 8 * PAGE_U64;
    mm.mmap_anonymous(
        &thread,
        parent,
        shared_base,
        PAGE_U64,
        rw,
        MAP_SHARED | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.write_guest_u64(parent, shared_base, 0x4444_4444_4444_4444)
        .unwrap();

    // Mark the middle page of the 3-page private VMA and the entire shared VMA DONTFORK.
    mm.madvise(
        &thread,
        parent,
        base + PAGE_U64,
        PAGE_U64,
        Madvise::DontFork,
    )
    .unwrap();
    mm.madvise(&thread, parent, shared_base, PAGE_U64, Madvise::DontFork)
        .unwrap();

    // Verify VMA split and DONTFORK flags on parent.
    let vmas = mm.list_vmas(parent).unwrap();
    let mid_vma = vmas
        .iter()
        .find(|v| v.start == base + PAGE_U64 && v.end == base + 2 * PAGE_U64)
        .expect("middle page must be split into its own VMA");
    assert!(mid_vma.flags.contains(MappingFlags::DONTFORK));
    let left_vma = vmas
        .iter()
        .find(|v| v.start == base && v.end == base + PAGE_U64)
        .expect("left VMA present");
    assert!(!left_vma.flags.contains(MappingFlags::DONTFORK));
    let right_vma = vmas
        .iter()
        .find(|v| v.start == base + 2 * PAGE_U64 && v.end == base + 3 * PAGE_U64)
        .expect("right VMA present");
    assert!(!right_vma.flags.contains(MappingFlags::DONTFORK));

    // Fork: child inherits pages 0 and 2, but NOT page 1 or shared_base.
    let child = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(
        mm.read_guest_u64(child, base).unwrap(),
        0x1111_1111_1111_1111
    );
    assert_eq!(
        mm.read_guest_u64(child, base + 2 * PAGE_U64).unwrap(),
        0x3333_3333_3333_3333
    );
    assert_eq!(
        mm.handle_fault(child, base + PAGE_U64, Access::READ),
        Err(FaultError::map_error(base + PAGE_U64))
    );
    assert_eq!(
        mm.backing_slice_for_page(child, base + PAGE_U64).unwrap(),
        None
    );
    assert_eq!(
        mm.handle_fault(child, shared_base, Access::READ),
        Err(FaultError::map_error(shared_base))
    );
    assert_eq!(mm.backing_slice_for_page(child, shared_base).unwrap(), None);

    // Parent retains its DONTFORK pages untouched and with refcount 1 (not shared with child).
    assert_eq!(
        mm.read_guest_u64(parent, base + PAGE_U64).unwrap(),
        0x2222_2222_2222_2222
    );
    assert_eq!(
        mm.read_guest_u64(parent, shared_base).unwrap(),
        0x4444_4444_4444_4444
    );
    let mid_slice = mm
        .backing_slice_for_page(parent, base + PAGE_U64)
        .unwrap()
        .expect("parent middle page still backed");
    assert_eq!(
        pool.page_refcount(mid_slice.extent, mid_slice.start_page),
        1
    );

    // MADV_DOFORK restores inheritance for subsequent forks.
    mm.madvise(&thread, parent, base + PAGE_U64, PAGE_U64, Madvise::DoFork)
        .unwrap();
    let child2 = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(
        mm.read_guest_u64(child2, base + PAGE_U64).unwrap(),
        0x2222_2222_2222_2222
    );
    assert_eq!(
        mm.handle_fault(child2, shared_base, Access::READ),
        Err(FaultError::map_error(shared_base))
    );

    // Regression: installed_prot on a DONTFORK page must stay RW across fork so a
    // subsequent MADV_DOFORK + fork properly write-protects the parent PTE for CoW.
    let cow_base = base + 16 * PAGE_U64;
    mm.mmap_anonymous(
        &thread,
        parent,
        cow_base,
        PAGE_U64,
        rw,
        MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
    )
    .unwrap();
    mm.handle_fault(parent, cow_base, Access::WRITE).unwrap();
    mm.write_guest_u64(parent, cow_base, 0xAAAA_BBBB_CCCC_DDDD)
        .unwrap();
    let pspace = mm.platform_space(parent).unwrap();
    assert_eq!(platform.lookup_page(pspace, cow_base).unwrap().prot, rw);

    mm.madvise(&thread, parent, cow_base, PAGE_U64, Madvise::DontFork)
        .unwrap();
    let cow_child1 = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(
        mm.handle_fault(cow_child1, cow_base, Access::READ),
        Err(FaultError::map_error(cow_base))
    );
    assert_eq!(
        platform.lookup_page(pspace, cow_base).unwrap().prot,
        rw,
        "DONTFORK page must remain writable in parent after fork"
    );

    mm.madvise(&thread, parent, cow_base, PAGE_U64, Madvise::DoFork)
        .unwrap();
    let cow_child2 = mm.fork_cow(&thread, parent).unwrap();
    assert_eq!(
        platform.lookup_page(pspace, cow_base).unwrap().prot,
        Prot::READ,
        "parent PTE must be write-protected after MADV_DOFORK + fork"
    );
    mm.handle_fault(parent, cow_base, Access::WRITE).unwrap();
    mm.write_guest_u64(parent, cow_base, 0x9999_8888_7777_6666)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(cow_child2, cow_base).unwrap(),
        0xAAAA_BBBB_CCCC_DDDD,
        "parent write after CoW break must not corrupt child2"
    );
    mm.destroy_address_space(&thread, cow_child1).unwrap();
    mm.destroy_address_space(&thread, cow_child2).unwrap();

    // Validation & error cases.
    assert_eq!(
        mm.madvise(&thread, parent, base + 1, PAGE_U64, Madvise::DontFork),
        Err(MmError::InvalidArgument)
    );
    assert_eq!(
        mm.madvise(
            &thread,
            parent,
            mm.layout().sigreturn_trampoline_page,
            PAGE_U64,
            Madvise::DontFork,
        ),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        mm.madvise(
            &thread,
            parent,
            base + 4 * PAGE_U64,
            PAGE_U64,
            Madvise::DontFork,
        ),
        Err(MmError::NotMapped)
    );
    assert_eq!(
        mm.madvise(&thread, parent, base, 0, Madvise::DontFork),
        Ok(())
    );

    mm.destroy_address_space(&thread, child2).unwrap();
    mm.destroy_address_space(&thread, child).unwrap();
    mm.destroy_address_space(&thread, parent).unwrap();
    drop(thread);
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}
