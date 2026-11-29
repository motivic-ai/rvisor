#![forbid(unsafe_code)]

//! Acceptance tests for Package R5 (`rvisor-kernel-mm` v0).
//!
//! Every required behaviour is exercised against `rvisor-kernel-mm`'s public API.

mod common;

use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED, MAP_FIXED_NOREPLACE, MAP_PRIVATE, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{SEGV_ACCERR, SEGV_MAPERR, SIGSEGV};
use rvisor_kernel_arch::arm64::ARM64_LAYOUT;
use rvisor_kernel_arch::{ActiveArch, Arch, Regs};
use rvisor_kernel_core::{Access, Exit, LockLevel, Platform, Prot, VcpuConfig, VcpuId};
use rvisor_kernel_frames::{ExtentPool, PAGE_SIZE};
use rvisor_kernel_mm::{
    ARM64_SIGRETURN_TRAMPOLINE, FaultError, FaultResolution, MappingKind, MmError, MmManager,
};
use rvisor_kernel_table::held_lock_count;

use common::{GuestOp, MockPlatform, PlatformOpKind, mock_host};

const PAGE_U64: u64 = PAGE_SIZE as u64;

#[test]
fn r5_brk_mmap_munmap_mprotect_enforce_rule_h2_layout() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
        .expect("MmManager::new_standalone");
    let thread = mm.quiescence().register();
    let as_h = mm
        .create_address_space(&thread)
        .expect("create_address_space");

    let layout = ARM64_LAYOUT;

    // 1. brk: reject reserved addresses in init_brk, then grow, sub-page adjust, and shrink.
    assert_eq!(
        mm.init_brk(as_h, layout.low_reserved.start),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        mm.init_brk(as_h, layout.vdso_reserved.start),
        Err(MmError::RuleH2Violation)
    );
    assert_eq!(
        mm.init_brk(as_h, layout.stub_reserved.start),
        Err(MmError::RuleH2Violation)
    );

    let brk_base = 0x0000_0000_0040_0000u64;
    mm.init_brk(as_h, brk_base).expect("init_brk");
    assert_eq!(mm.brk(&thread, as_h, 0).unwrap(), brk_base);

    // Grow brk by 1.5 pages -> exact byte brk returned, 2 pages mapped.
    let brk_1 = brk_base + PAGE_U64 + 1024;
    assert_eq!(mm.brk(&thread, as_h, brk_1).unwrap(), brk_1);
    mm.write_guest_u64(as_h, brk_base + 16, 0x1122_3344_5566_7788)
        .unwrap();
    mm.write_guest_u64(as_h, brk_base + PAGE_U64 + 8, 0xAABB_CCDD_EEFF_0011)
        .unwrap();
    assert_eq!(
        mm.read_guest_u64(as_h, brk_base + PAGE_U64 + 8).unwrap(),
        0xAABB_CCDD_EEFF_0011
    );

    // Grow further to 4 pages; verify VMA coalesces into one contiguous Brk VMA.
    let brk_2 = brk_base + 4 * PAGE_U64;
    assert_eq!(mm.brk(&thread, as_h, brk_2).unwrap(), brk_2);
    let brk_vma = mm.lookup_vma(as_h, brk_base).unwrap().expect("brk VMA");
    assert_eq!(brk_vma.start, brk_base);
    assert_eq!(brk_vma.end, brk_2);
    assert_eq!(brk_vma.kind, MappingKind::Brk);

    // Linux failure semantics: invalid / below-start / Rule-H2-violating brk returns unchanged brk!
    assert_eq!(
        mm.brk(&thread, as_h, layout.low_reserved.start + PAGE_U64)
            .unwrap(),
        brk_2
    );
    assert_eq!(
        mm.brk(&thread, as_h, layout.vdso_reserved.start).unwrap(),
        brk_2
    );
    assert_eq!(
        mm.brk(&thread, as_h, layout.stub_reserved.start).unwrap(),
        brk_2
    );
    assert_eq!(mm.brk(&thread, as_h, u64::MAX).unwrap(), brk_2);

    // Shrink brk back down to 1 page -> upper 3 pages are unmapped and fault SEGV_MAPERR.
    let brk_shrunk = brk_base + 512;
    assert_eq!(mm.brk(&thread, as_h, brk_shrunk).unwrap(), brk_shrunk);
    assert_eq!(
        mm.read_guest_u64(as_h, brk_base + 16).unwrap(),
        0x1122_3344_5566_7788
    );
    assert_eq!(
        mm.handle_fault(as_h, brk_base + PAGE_U64, Access::READ),
        Err(FaultError::map_error(brk_base + PAGE_U64))
    );

    // 2. Anonymous top-down mmap, MAP_FIXED, and MAP_FIXED_NOREPLACE.
    let anon_len = 4 * PAGE_U64;
    let anon_addr = mm
        .mmap_anonymous_abi(
            &thread,
            as_h,
            0,
            anon_len,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .expect("anonymous top-down mmap");
    assert!(layout.is_user_mappable(anon_addr, anon_len));
    assert!(!layout.overlaps_reserved(anon_addr, anon_len));
    assert!(anon_addr + anon_len <= layout.default_mmap_top);

    // Populate all 4 pages so they are resident in ExtentPool.
    for p in 0..4u64 {
        mm.write_guest_u64(as_h, anon_addr + p * PAGE_U64, 0xCAFE_0000 + p)
            .unwrap();
    }

    // MAP_FIXED_NOREPLACE onto existing VMA fails with Exists.
    assert_eq!(
        mm.mmap_anonymous_abi(
            &thread,
            as_h,
            anon_addr,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
        ),
        Err(MmError::Exists)
    );

    // MAP_FIXED at an explicit user address succeeds and replaces overlapped page cleanly.
    let fixed_addr = 0x0000_0000_2000_0000u64;
    assert_eq!(
        mm.mmap_anonymous_abi(
            &thread,
            as_h,
            fixed_addr,
            2 * PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap(),
        fixed_addr
    );
    mm.write_guest_u64(as_h, fixed_addr, 0xDEAD_BEEF).unwrap();
    // Overwrite first page with fresh anonymous MAP_FIXED -> zeroed!
    assert_eq!(
        mm.mmap_anonymous_abi(
            &thread,
            as_h,
            fixed_addr,
            PAGE_U64,
            PROT_READ | PROT_WRITE,
            MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
        )
        .unwrap(),
        fixed_addr
    );
    assert_eq!(mm.read_guest_u64(as_h, fixed_addr).unwrap(), 0);

    // 3. munmap splitting the middle 2 pages out of the 4-page anonymous VMA.
    mm.munmap(&thread, as_h, anon_addr + PAGE_U64, 2 * PAGE_U64)
        .expect("middle split munmap");
    let left_vma = mm.lookup_vma(as_h, anon_addr).unwrap().expect("left VMA");
    let right_vma = mm
        .lookup_vma(as_h, anon_addr + 3 * PAGE_U64)
        .unwrap()
        .expect("right VMA");
    assert_eq!(
        (left_vma.start, left_vma.end),
        (anon_addr, anon_addr + PAGE_U64)
    );
    assert_eq!(
        (right_vma.start, right_vma.end),
        (anon_addr + 3 * PAGE_U64, anon_addr + 4 * PAGE_U64)
    );
    assert_eq!(mm.lookup_vma(as_h, anon_addr + PAGE_U64).unwrap(), None);
    assert_eq!(mm.lookup_vma(as_h, anon_addr + 2 * PAGE_U64).unwrap(), None);
    assert_eq!(mm.read_guest_u64(as_h, anon_addr).unwrap(), 0xCAFE_0000);
    assert_eq!(
        mm.read_guest_u64(as_h, anon_addr + 3 * PAGE_U64).unwrap(),
        0xCAFE_0003
    );

    // 4. mprotect splitting a 3-page mapping and enforcing new permissions.
    let mp_addr = mm
        .mmap_anonymous(
            &thread,
            as_h,
            0,
            3 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.write_guest_u64(as_h, mp_addr + PAGE_U64, 0x5555_AAAA)
        .unwrap();
    mm.mprotect(&thread, as_h, mp_addr + PAGE_U64, PAGE_U64, Prot::READ)
        .expect("middle mprotect RO");
    assert_eq!(
        mm.lookup_vma(as_h, mp_addr).unwrap().unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    assert_eq!(
        mm.lookup_vma(as_h, mp_addr + PAGE_U64)
            .unwrap()
            .unwrap()
            .prot,
        Prot::READ
    );
    assert_eq!(
        mm.lookup_vma(as_h, mp_addr + 2 * PAGE_U64)
            .unwrap()
            .unwrap()
            .prot,
        Prot::READ.union(Prot::WRITE)
    );
    // Writing to the now-read-only middle page must fail with SEGV_ACCERR / Fault.
    assert_eq!(
        mm.handle_fault(as_h, mp_addr + PAGE_U64, Access::WRITE),
        Err(FaultError::access_error(mp_addr + PAGE_U64))
    );
    assert!(matches!(
        mm.write_guest_u64(as_h, mp_addr + PAGE_U64, 1),
        Err(MmError::Fault { .. })
    ));
    assert_eq!(
        mm.read_guest_u64(as_h, mp_addr + PAGE_U64).unwrap(),
        0x5555_AAAA
    );

    // 5. Exhaustive Rule H2 rejection checks across low_reserved, vdso_reserved, and stub_reserved.
    let reserved_probes: &[(u64, u64)] = &[
        (layout.low_reserved.start, PAGE_U64),
        (layout.low_reserved.end - PAGE_U64, 2 * PAGE_U64),
        (layout.vdso_reserved.start, PAGE_U64),
        (layout.sigreturn_trampoline_page, PAGE_U64),
        (layout.vdso_reserved.start - PAGE_U64, 2 * PAGE_U64),
        (layout.stub_reserved.start, PAGE_U64),
        (layout.stub_reserved.end - PAGE_U64, PAGE_U64),
    ];

    for &(bad_addr, bad_len) in reserved_probes {
        assert_eq!(
            mm.mmap_anonymous(
                &thread,
                as_h,
                bad_addr,
                bad_len,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            ),
            Err(MmError::RuleH2Violation),
            "MAP_FIXED must reject reserved range [{bad_addr:#x}, +{bad_len:#x})"
        );
        assert_eq!(
            mm.mmap_anonymous(
                &thread,
                as_h,
                bad_addr,
                bad_len,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE,
            ),
            Err(MmError::RuleH2Violation),
            "MAP_FIXED_NOREPLACE must reject reserved range [{bad_addr:#x}, +{bad_len:#x})"
        );
        assert_eq!(
            mm.munmap(&thread, as_h, bad_addr, bad_len),
            Err(MmError::RuleH2Violation),
            "munmap must reject reserved range [{bad_addr:#x}, +{bad_len:#x})"
        );
        assert_eq!(
            mm.mprotect(&thread, as_h, bad_addr, bad_len, Prot::READ),
            Err(MmError::RuleH2Violation),
            "mprotect must reject reserved range [{bad_addr:#x}, +{bad_len:#x})"
        );
    }

    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn r5_trampoline_page_mapped_rx_and_immutable_at_fixed_address() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
        .expect("MmManager::new_standalone");
    let thread = mm.quiescence().register();

    let as1 = mm.create_address_space(&thread).unwrap();
    let as2 = mm.create_address_space(&thread).unwrap();

    let tramp_page = ARM64_LAYOUT.sigreturn_trampoline_page;
    let tramp_addr = ARM64_LAYOUT.sigreturn_trampoline_addr;
    let expected_prot = Prot::READ.union(Prot::EXEC);

    // Every newly created address space maps the fixed trampoline page RX (never writable)
    // and shares the single physical trampoline page in ExtentPool.
    assert_eq!(pool.live_frames(), 1);
    assert_eq!(pool.page_refcount(mm.trampoline_slice().extent, 0), 3); // manager + as1 + as2

    for as_h in [as1, as2] {
        let vma = mm
            .lookup_vma(as_h, tramp_page)
            .unwrap()
            .expect("trampoline VMA must exist");
        assert_eq!(vma.start, tramp_page);
        assert_eq!(vma.end, tramp_page + PAGE_U64);
        assert_eq!(vma.prot, expected_prot);
        assert!(!vma.prot.write());
        assert_eq!(vma.kind, MappingKind::Trampoline);
        assert!(vma.flags.is_immutable());

        // Platform mapping is already installed RX at the exact Rule H2 address.
        assert_eq!(
            mm.installed_prot(as_h, tramp_page).unwrap(),
            Some(expected_prot)
        );
        let pspace = mm.platform_space(as_h).unwrap();
        let mapped = platform
            .lookup_page(pspace, tramp_page)
            .expect("platform must map trampoline page");
        assert_eq!(mapped.prot, expected_prot);
        assert!(!mapped.prot.write());

        // Reading via copy_in and simulated guest instruction fetch returns exact arm64 bytes.
        let mut buf = [0u8; ARM64_SIGRETURN_TRAMPOLINE.len()];
        mm.copy_in(as_h, tramp_addr, &mut buf).unwrap();
        assert_eq!(buf, ARM64_SIGRETURN_TRAMPOLINE);

        let vcpu = platform
            .new_vcpu(&VcpuConfig {
                id: VcpuId(0),
                cpu_features: Default::default(),
            })
            .unwrap();
        platform.push_op(
            vcpu,
            GuestOp::ExecFetch {
                addr: tramp_addr,
                len: ARM64_SIGRETURN_TRAMPOLINE.len(),
            },
        );
        let mut regs = Regs::default();
        assert_eq!(
            platform.run(vcpu, pspace, &mut regs).unwrap(),
            Exit::Syscall
        );
        assert_eq!(
            platform.fetched_insn_bytes(vcpu),
            ARM64_SIGRETURN_TRAMPOLINE
        );

        // Guest munmap, mprotect, MAP_FIXED, copy_out, and write faults targeting trampoline/vdso MUST fail.
        assert_eq!(
            mm.munmap(&thread, as_h, tramp_page, PAGE_U64),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            mm.munmap(
                &thread,
                as_h,
                ARM64_LAYOUT.vdso_reserved.start,
                ARM64_LAYOUT.vdso_reserved.len()
            ),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            mm.mprotect(
                &thread,
                as_h,
                tramp_page,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE).union(Prot::EXEC)
            ),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            mm.mprotect(&thread, as_h, tramp_page, PAGE_U64, Prot::NONE),
            Err(MmError::RuleH2Violation)
        );
        assert_eq!(
            mm.mmap_anonymous(
                &thread,
                as_h,
                tramp_page,
                PAGE_U64,
                Prot::READ.union(Prot::WRITE),
                MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED,
            ),
            Err(MmError::RuleH2Violation)
        );
        assert!(matches!(
            mm.copy_out(as_h, tramp_addr, &[0xFF; 4]),
            Err(MmError::Fault { .. })
        ));
        assert_eq!(
            mm.handle_fault(as_h, tramp_addr, Access::WRITE),
            Err(FaultError::access_error(tramp_addr))
        );
        assert_eq!(
            mm.handle_fault(as_h, tramp_addr, Access::UNKNOWN),
            Err(FaultError::access_error(tramp_addr))
        );

        // Verify trampoline bytes and RX permissions remain completely intact.
        mm.copy_in(as_h, tramp_addr, &mut buf).unwrap();
        assert_eq!(buf, ARM64_SIGRETURN_TRAMPOLINE);
        assert_eq!(
            mm.installed_prot(as_h, tramp_page).unwrap(),
            Some(expected_prot)
        );
    }

    mm.destroy_address_space(&thread, as1).unwrap();
    mm.destroy_address_space(&thread, as2).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn r5_imprecise_ptrace_fault_read_then_write_breaks_cow() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
        .expect("MmManager::new_standalone");
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // Allocate a 2-page extent and stamp known contents into both pages.
    let orig_slice = pool.alloc_extent(2).unwrap();
    let orig_val0 = 0x1122_3344_5566_7788u64;
    let orig_val1 = 0x99AA_BBCC_DDEE_FF00u64;
    pool.write_u64(orig_slice.extent, 64, orig_val0).unwrap();
    pool.write_u64(orig_slice.extent, PAGE_U64 + 64, orig_val1)
        .unwrap();

    // Map the extent as a shared CoW writable VMA (map_cow_extent bumps refcount -> 2).
    let base_va = 0x0000_0000_3000_0000u64;
    mm.map_cow_extent(
        &thread,
        as_h,
        base_va,
        orig_slice,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();
    assert_eq!(pool.page_refcount(orig_slice.extent, 0), 2);
    assert_eq!(pool.page_refcount(orig_slice.extent, 1), 2);
    assert_eq!(mm.installed_prot(as_h, base_va).unwrap(), None);

    // Run a simulated ptrace vCPU: first READ at base_va + 64, then WRITE at base_va + 64.
    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(1),
            cpu_features: Default::default(),
        })
        .unwrap();
    let new_val0 = 0xDEAD_BEEF_CAFE_BABEu64;
    platform.push_op(vcpu, GuestOp::ReadU64(base_va + 64));
    platform.push_op(vcpu, GuestOp::WriteU64(base_va + 64, new_val0));
    platform.push_op(vcpu, GuestOp::ReadU64(base_va + 64));
    let mut regs = Regs::default();

    // Fault 1: Guest read on unmapped shared page -> ptrace reports Access::UNKNOWN.
    let exit1 = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(
        exit1,
        Exit::Fault {
            addr: base_va + 64,
            access: Access::UNKNOWN
        }
    );
    let res1 = mm
        .handle_fault(as_h, base_va + 64, Access::UNKNOWN)
        .expect("first UNKNOWN fault maps READ only");
    assert_eq!(
        res1,
        FaultResolution::Mapped {
            page_va: base_va,
            installed_prot: Prot::READ
        }
    );
    assert!(!res1.cow_broken());
    // Sharing must NOT be broken on read!
    assert_eq!(pool.page_refcount(orig_slice.extent, 0), 2);
    assert_eq!(mm.installed_prot(as_h, base_va).unwrap(), Some(Prot::READ));
    assert_eq!(
        platform.lookup_page(pspace, base_va).unwrap().prot,
        Prot::READ
    );

    // Resume vCPU: ReadU64 succeeds (return reg == orig_val0), then WriteU64 traps with Access::UNKNOWN!
    let exit2 = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(ActiveArch::syscall_ret(&regs), orig_val0);
    assert_eq!(
        exit2,
        Exit::Fault {
            addr: base_va + 64,
            access: Access::UNKNOWN
        }
    );

    // Fault 2: Second Access::UNKNOWN fault on page ALREADY mapped READ -> mm infers WRITE,
    // breaks CoW into a fresh private extent, and upgrades protection to READ | WRITE!
    let res2 = mm
        .handle_fault(as_h, base_va + 64, Access::UNKNOWN)
        .expect("second UNKNOWN fault infers write and breaks CoW");
    assert_eq!(
        res2,
        FaultResolution::CowBroken {
            page_va: base_va,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );
    assert!(res2.cow_broken());
    assert_eq!(
        mm.installed_prot(as_h, base_va).unwrap(),
        Some(Prot::READ.union(Prot::WRITE))
    );
    assert_eq!(
        platform.lookup_page(pspace, base_va).unwrap().prot,
        Prot::READ.union(Prot::WRITE)
    );
    // Page 0 dropped refcount 2 -> 1 on original extent; untouched page 1 STILL shared (refcount 2)!
    assert_eq!(pool.page_refcount(orig_slice.extent, 0), 1);
    assert_eq!(pool.page_refcount(orig_slice.extent, 1), 2);

    // Resume vCPU: WriteU64 writes new_val0 into the private extent, then ReadU64 reads it back!
    let exit3 = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(exit3, Exit::Syscall);
    assert_eq!(ActiveArch::syscall_ret(&regs), new_val0);
    assert_eq!(mm.read_guest_u64(as_h, base_va + 64).unwrap(), new_val0);

    // Original shared extent is 100% untouched!
    assert_eq!(pool.read_u64(orig_slice.extent, 64).unwrap(), orig_val0);
    assert_eq!(
        pool.read_u64(orig_slice.extent, PAGE_U64 + 64).unwrap(),
        orig_val1
    );

    pool.release_range(orig_slice).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn r5_guest_copy_breaks_sharing_holds_active_lock_and_marks_dirty() {
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = Arc::new(
        MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
            .expect("MmManager::new_standalone"),
    );
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();

    // Allocate a 4-page extent filled with deterministic bytes and map it shared CoW (refcount 2).
    let orig_slice = pool.alloc_extent(4).unwrap();
    let orig_bytes: Vec<u8> = (0..(4 * PAGE_SIZE))
        .map(|i| ((i * 29 + 7) & 0xFF) as u8)
        .collect();
    pool.copy_to_guest(orig_slice.extent, 0, &orig_bytes)
        .unwrap();

    let base_va = 0x0000_0000_4000_0000u64;
    mm.map_cow_extent(
        &thread,
        as_h,
        base_va,
        orig_slice,
        Prot::READ.union(Prot::WRITE),
    )
    .unwrap();
    // Drain setup dirty bits so only our copy_out writes appear in the next drain.
    let _ = pool.drain_dirty();

    // (1) & (3): Copy across pages 1 and 2 (straddling the page 1 -> page 2 boundary).
    let write_va = base_va + PAGE_U64 + 2048;
    let payload: Vec<u8> = (0..PAGE_SIZE)
        .map(|i| ((i * 13 + 0xA5) & 0xFF) as u8)
        .collect();
    mm.copy_out(as_h, write_va, &payload)
        .expect("copy_out onto shared CoW range");

    // Verify guest memory has the new bytes across pages 1..=2 and untouched bytes on pages 0 and 3.
    let mut read_back = vec![0u8; payload.len()];
    mm.copy_in(as_h, write_va, &mut read_back).unwrap();
    assert_eq!(read_back, payload);

    let mut page0_read = vec![0u8; PAGE_SIZE];
    mm.copy_in(as_h, base_va, &mut page0_read).unwrap();
    assert_eq!(&page0_read[..], &orig_bytes[..PAGE_SIZE]);

    // Original shared extent is 100% untouched!
    let mut orig_check = vec![0u8; 4 * PAGE_SIZE];
    pool.copy_from_guest(orig_slice.extent, 0, &mut orig_check)
        .unwrap();
    assert_eq!(orig_check, orig_bytes);

    // Pages 1 and 2 broke CoW (orig refcount 2 -> 1); untouched pages 0 and 3 stayed shared (refcount 2)!
    assert_eq!(pool.page_refcount(orig_slice.extent, 0), 2);
    assert_eq!(pool.page_refcount(orig_slice.extent, 1), 1);
    assert_eq!(pool.page_refcount(orig_slice.extent, 2), 1);
    assert_eq!(pool.page_refcount(orig_slice.extent, 3), 2);

    // Verify R2's software dirty set recorded EVERY written 4 KiB page (pages 1 and 2)
    // and did NOT mark untouched pages 0 or 3!
    let p1_slice = mm
        .backing_slice_for_page(as_h, base_va + PAGE_U64)
        .unwrap()
        .expect("page 1 backing");
    let p2_slice = mm
        .backing_slice_for_page(as_h, base_va + 2 * PAGE_U64)
        .unwrap()
        .expect("page 2 backing");
    assert_ne!(p1_slice.extent, orig_slice.extent);
    assert_ne!(p2_slice.extent, orig_slice.extent);

    let dp1 = pool
        .dirty_page_for(p1_slice.extent, p1_slice.start_page)
        .unwrap();
    let dp2 = pool
        .dirty_page_for(p2_slice.extent, p2_slice.start_page)
        .unwrap();
    let dp0 = pool.dirty_page_for(orig_slice.extent, 0).unwrap();
    let dp3 = pool.dirty_page_for(orig_slice.extent, 3).unwrap();

    let dirty = pool.drain_dirty();
    assert!(dirty.contains(dp1), "written page 1 must be marked dirty");
    assert!(dirty.contains(dp2), "written page 2 must be marked dirty");
    assert!(!dirty.contains(dp0), "untouched page 0 must not be dirty");
    assert!(!dirty.contains(dp3), "untouched page 3 must not be dirty");

    // (2a) Direct lock-mode verification:
    // - Holding AddressSpaceActive SHARED on thread A allows concurrent resident copy_out on thread B
    //   (proving copy_out acquires AddressSpaceActive SHARED, not exclusive).
    let active_r = mm.active_lock().read(mm.as_table(), as_h).unwrap();
    let mm_clone = Arc::clone(&mm);
    let h_shared = thread::spawn(move || {
        mm_clone
            .copy_out(as_h, base_va + PAGE_U64, &[0x42; 64])
            .expect("resident copy_out must succeed concurrently with shared AddressSpaceActive");
    });
    h_shared.join().unwrap();
    drop(active_r);

    // - Holding AddressSpaceActive EXCLUSIVE on thread A BLOCKS resident copy_out on thread B
    //   until released (proving fork_cow taking AddressSpaceActive exclusive cannot interleave mid-copy).
    let active_w = mm.active_lock().write(mm.as_table(), as_h).unwrap();
    let started = Arc::new(Barrier::new(2));
    let completed = Arc::new(AtomicBool::new(false));
    let mm_clone2 = Arc::clone(&mm);
    let started2 = Arc::clone(&started);
    let completed2 = Arc::clone(&completed);
    let h_excl = thread::spawn(move || {
        started2.wait();
        mm_clone2
            .copy_out(as_h, base_va + PAGE_U64, &[0x77; 64])
            .expect("copy_out succeeds after exclusive lock drops");
        completed2.store(true, Ordering::Release);
    });
    started.wait();
    thread::sleep(Duration::from_millis(25));
    assert!(
        !completed.load(Ordering::Acquire),
        "copy_out MUST block while AddressSpaceActive is held exclusive"
    );
    drop(active_w);
    h_excl.join().unwrap();
    assert!(completed.load(Ordering::Acquire));

    // (2b) Real multi-threaded race: concurrent copy_out vs fork_cow on a 4-page region.
    // Every forked child must observe a consistent snapshot (uniform byte pattern across all 4 pages)
    // and its bytes must NEVER change after fork_cow returns!
    let race_va = mm
        .mmap_anonymous(
            &thread,
            as_h,
            0,
            4 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    mm.copy_out(as_h, race_va, &vec![1u8; 4 * PAGE_SIZE])
        .unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let forks_done = Arc::new(AtomicUsize::new(0));
    let mm_writer = Arc::clone(&mm);
    let stop_w = Arc::clone(&stop);
    let writer = thread::spawn(move || {
        let mut gen_byte = 2u8;
        let mut buf = vec![0u8; 4 * PAGE_SIZE];
        while !stop_w.load(Ordering::Relaxed) {
            buf.fill(gen_byte);
            mm_writer.copy_out(as_h, race_va, &buf).unwrap();
            gen_byte = gen_byte.wrapping_add(1).max(1);
        }
    });

    let mut child_buf = vec![0u8; 4 * PAGE_SIZE];
    let mut child_recheck = vec![0u8; 4 * PAGE_SIZE];
    for _ in 0..40 {
        let child = mm.fork_cow(&thread, as_h).unwrap();
        mm.copy_in(child, race_va, &mut child_buf).unwrap();
        let first = child_buf[0];
        assert!(
            child_buf.iter().all(|&b| b == first),
            "fork_cow observed a torn copy_out (expected uniform byte {first:#x})"
        );
        // Yield while writer keeps mutating parent, then verify child is STILL identical!
        thread::yield_now();
        mm.copy_in(child, race_va, &mut child_recheck).unwrap();
        assert_eq!(
            child_recheck, child_buf,
            "parent copy_out mutated child memory after fork_cow returned!"
        );
        mm.destroy_address_space(&thread, child).unwrap();
        forks_done.fetch_add(1, Ordering::Relaxed);
    }
    stop.store(true, Ordering::Relaxed);
    writer.join().unwrap();
    assert_eq!(forks_done.load(Ordering::Relaxed), 40);

    pool.release_range(orig_slice).unwrap();
    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}

#[test]
fn r5_fault_path_lock_order_and_linux_platform_integration() {
    // Note: Once Package R3 (`rvisor-kernel-platform`'s Linux arm64 ptrace backend)
    // merges to `main`, we will also add a live Linux arm64 ptrace backend test
    // alongside this realistic host-memory-backed MockPlatform integration test.
    let host = mock_host();
    let _guard = host.shared_guard();

    let pool = Arc::new(ExtentPool::new());
    let platform = MockPlatform::new_arm64_ptrace(host);
    let mm = MmManager::new_standalone(Arc::clone(&pool), Arc::clone(&platform))
        .expect("MmManager::new_standalone");
    let thread = mm.quiescence().register();
    let as_h = mm.create_address_space(&thread).unwrap();
    let pspace = mm.platform_space(as_h).unwrap();

    // 1. Verify strict LockLevel ordering: AddressSpaceMapping (40) -> AddressSpaceActive (100)
    //    succeeds, while reverse order Active (100) -> Mapping (40) fails with LockOrderError!
    {
        let map_g = mm.mapping_lock().read(mm.as_table(), as_h).unwrap();
        let active_g = mm
            .active_lock()
            .try_write_checked(mm.as_table(), as_h)
            .expect("Mapping (40) -> Active (100) must satisfy LockLevel order")
            .unwrap();
        drop(map_g); // Out-of-order release of outer Mapping lock while keeping Active!
        assert_eq!(held_lock_count(), 1);
        drop(active_g);
        assert_eq!(held_lock_count(), 0);

        let active_only = mm.active_lock().read(mm.as_table(), as_h).unwrap();
        let rev = mm.mapping_lock().try_read_checked(mm.as_table(), as_h);
        assert!(
            rev.is_err(),
            "Active (100) -> Mapping (40) MUST fail LockLevel ordering"
        );
        drop(active_only);
        assert_eq!(held_lock_count(), 0);
    }

    // 2. End-to-end guest fault -> map -> write -> read-back loop, verifying lock state
    //    inside Platform::map, Platform::protect, and Platform::unmap.
    let va = mm
        .mmap_anonymous(
            &thread,
            as_h,
            0,
            2 * PAGE_U64,
            Prot::READ.union(Prot::WRITE),
            MAP_PRIVATE | MAP_ANONYMOUS,
        )
        .unwrap();
    let _ = platform.take_events();

    let vcpu = platform
        .new_vcpu(&VcpuConfig {
            id: VcpuId(0),
            cpu_features: Default::default(),
        })
        .unwrap();
    let sentinel = 0x0123_4567_89AB_CDEFu64;
    platform.push_op(vcpu, GuestOp::WriteU64(va + 128, sentinel));
    platform.push_op(vcpu, GuestOp::ReadU64(va + 128));
    let mut regs = Regs::default();

    // First run faults on the unmapped demand-zero page.
    let exit = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(
        exit,
        Exit::Fault {
            addr: va + 128,
            access: Access::UNKNOWN
        }
    );

    // Handle fault: must acquire AddressSpaceMapping -> AddressSpaceActive, then RELEASE
    // AddressSpaceMapping BEFORE calling Platform::map!
    let res = mm.handle_fault(as_h, va + 128, Access::UNKNOWN).unwrap();
    assert_eq!(
        res,
        FaultResolution::Mapped {
            page_va: va,
            installed_prot: Prot::READ.union(Prot::WRITE)
        }
    );
    assert_eq!(held_lock_count(), 0);

    let events = platform.take_events();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].kind, PlatformOpKind::Map);
    assert_eq!(events[0].range.start, va);
    // Default fault-around backs the whole 2-page VMA in this single `Platform::map`.
    assert_eq!(events[0].range.len, 2 * PAGE_U64);
    assert_eq!(events[0].prot, Some(Prot::READ.union(Prot::WRITE)));
    assert!(
        !events[0].holding_mapping_lock,
        "AddressSpaceMapping MUST be released before Platform::map"
    );
    assert!(
        events[0].holding_active_lock,
        "AddressSpaceActive MUST be held during Platform::map"
    );
    assert_eq!(events[0].held_locks, 1);
    assert_eq!(
        events[0].max_held_level,
        Some(LockLevel::AddressSpaceActive)
    );

    // Resume guest: writes `sentinel` directly into the mapped page and reads it back!
    let exit2 = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(exit2, Exit::Syscall);
    assert_eq!(ActiveArch::syscall_ret(&regs), sentinel);
    assert_eq!(mm.read_guest_u64(as_h, va + 128).unwrap(), sentinel);

    // Verify mprotect and munmap also release AddressSpaceMapping before Platform::protect/unmap.
    mm.mprotect(&thread, as_h, va, PAGE_U64, Prot::READ)
        .unwrap();
    let prot_events = platform.take_events();
    assert_eq!(prot_events.len(), 1);
    assert_eq!(prot_events[0].kind, PlatformOpKind::Protect);
    assert!(!prot_events[0].holding_mapping_lock);
    assert!(prot_events[0].holding_active_lock);
    assert_eq!(prot_events[0].held_locks, 1);

    // Guest write to now-RO page faults and produces SIGSEGV / SEGV_ACCERR.
    platform.push_op(vcpu, GuestOp::WriteU64(va + 128, 0x9999));
    let exit3 = platform.run(vcpu, pspace, &mut regs).unwrap();
    assert_eq!(
        exit3,
        Exit::Fault {
            addr: va + 128,
            access: Access::UNKNOWN
        }
    );
    let ferr = mm
        .handle_fault(as_h, va + 128, Access::UNKNOWN)
        .unwrap_err();
    assert_eq!(ferr, FaultError::access_error(va + 128));
    let siginfo = ferr.to_siginfo().unwrap();
    assert_eq!(siginfo.signo, SIGSEGV);
    assert_eq!(siginfo.code, SEGV_ACCERR);
    assert_eq!(siginfo.addr(), va + 128);

    // Unmapped address fault produces SIGSEGV / SEGV_MAPERR.
    let unmapped_va = 0x0000_0000_5555_0000u64;
    let map_err = mm
        .handle_fault(as_h, unmapped_va, Access::UNKNOWN)
        .unwrap_err();
    assert_eq!(map_err, FaultError::map_error(unmapped_va));
    let map_si = map_err.to_siginfo().unwrap();
    assert_eq!(map_si.signo, SIGSEGV);
    assert_eq!(map_si.code, SEGV_MAPERR);
    assert_eq!(map_si.addr(), unmapped_va);

    // munmap must release AddressSpaceMapping before calling Platform::unmap.
    mm.munmap(&thread, as_h, va, 2 * PAGE_U64).unwrap();
    let unmap_events = platform.take_events();
    assert_eq!(unmap_events.len(), 1);
    assert_eq!(unmap_events[0].kind, PlatformOpKind::Unmap);
    assert!(!unmap_events[0].holding_mapping_lock);
    assert!(unmap_events[0].holding_active_lock);
    assert_eq!(unmap_events[0].held_locks, 1);

    mm.destroy_address_space(&thread, as_h).unwrap();
    drop(mm);
    assert_eq!(pool.live_frames(), 0);
}
