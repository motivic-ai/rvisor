#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, CpuFeatures, DEFAULT_FP_LAYOUT, FpState, GeneralRegs, Regs, UserPtRegs,
};
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::{
    AddressRange, AddressSpaceLayout, Arch, FpStateLayout, VDSO_CODE_PAGE_OFFSET,
    VDSO_GUARD_PAGE_OFFSET, VDSO_VVAR_PAGE_OFFSET,
};

#[test]
fn arm64_reg_layouts_match_linux_uapi() {
    // struct user_pt_regs: 31*8 + sp + pc + pstate = 272 bytes
    assert_eq!(size_of::<UserPtRegs>(), 272);
    // Regs (GeneralRegs): UserPtRegs (272) + tpidr_el0 (8) + orig_x0 (8) = 288 bytes, zero padding.
    // FP state is stored separately from Regs (Issue #20) so it does not ride by value on Platform::run.
    assert_eq!(size_of::<GeneralRegs>(), 288);
    assert_eq!(size_of::<Regs>(), 288);
    assert_eq!(align_of::<Regs>(), 8);
    // struct user_fpsimd_state: 32*16 + fpsr + fpcr + 8-byte align tail = 528 bytes
    assert_eq!(size_of::<FpState>(), 528);
    assert_eq!(align_of::<FpState>(), 16);
    assert_eq!(size_of::<FpStateLayout>(), 16);
    assert_eq!(Arm64::DEFAULT_FP_LAYOUT, DEFAULT_FP_LAYOUT);
    assert_eq!(DEFAULT_FP_LAYOUT.size, 528);
    assert_eq!(DEFAULT_FP_LAYOUT.align, 16);
    // CpuFeatures: 8*u64 + 2*u32 = 72 bytes, zero implicit padding.
    assert_eq!(size_of::<CpuFeatures>(), 72);

    let mut regs = Regs::default();
    Arm64::set_tls(&mut regs, 0x1234_5678_9ABC_DEF0);
    assert_eq!(Arm64::tls(&regs), 0x1234_5678_9ABC_DEF0);
    Arm64::set_ip(&mut regs, 0x40_0000);
    Arm64::set_sp(&mut regs, ARM64_LAYOUT.default_stack_top);
    assert_eq!(Arm64::ip(&regs), 0x40_0000);
    assert_eq!(Arm64::sp(&regs), ARM64_LAYOUT.default_stack_top);

    let baseline = CpuFeatures {
        hwcap: 0x3,
        ctr_el0: 0x8444_c004,
        ..CpuFeatures::default()
    };
    let superset = CpuFeatures {
        hwcap: 0x7,
        ctr_el0: 0x8444_c004,
        ..CpuFeatures::default()
    };
    assert!(superset.is_superset_of(&baseline));
    assert!(!baseline.is_superset_of(&superset));
}

#[test]
fn rule_h2_arm64_layout_invariants() {
    let l = ARM64_LAYOUT;
    assert_eq!(l.page_size, 4096);
    assert_eq!(l.low_reserved.start, 0);
    assert_eq!(l.low_reserved.end, l.user_mappable.start);
    assert_eq!(l.user_mappable.end, l.vdso_reserved.start);
    assert_eq!(l.vdso_reserved.end, l.guest_max_addr);
    assert_eq!(l.guest_max_addr, l.stub_reserved.start);

    // Signal-return trampoline page is fixed, page-aligned, inside vdso_reserved,
    // and outside user_mappable so guest mmap cannot clobber it.
    assert_eq!(l.sigreturn_trampoline_page % l.page_size, 0);
    assert!(
        l.vdso_reserved
            .contains_range(l.sigreturn_trampoline_page, l.page_size)
    );
    assert!(!l.is_user_mappable(l.sigreturn_trampoline_page, l.page_size));
    assert!(l.overlaps_reserved(l.sigreturn_trampoline_page, l.page_size));
    assert!(l.overlaps_reserved(0, l.page_size));
    assert!(l.overlaps_reserved(l.stub_reserved.start, l.page_size));

    // Default stack, mmap top, and PIE base sit cleanly in user_mappable.
    assert!(l.user_mappable.contains(l.default_stack_top));
    assert_eq!(l.default_stack_top % 16, 0);
    assert!(l.user_mappable.contains(l.default_mmap_top));
    assert!(l.user_mappable.contains(l.default_pie_base));
    assert!(l.default_pie_base < l.default_mmap_top);
    assert!(l.default_mmap_top < l.default_stack_top);
}

#[test]
fn rule_h2_vdso_window_page_helpers() {
    assert_eq!(VDSO_GUARD_PAGE_OFFSET, 1);
    assert_eq!(VDSO_VVAR_PAGE_OFFSET, 2);
    assert_eq!(VDSO_CODE_PAGE_OFFSET, 3);

    for l in [ARM64_LAYOUT, X86_64_LAYOUT] {
        let tramp = l.sigreturn_trampoline_page;
        let guard = l.vdso_guard_page().expect("vdso guard page");
        let vvar = l.vvar_page().expect("vvar page");
        let vdso = l.vdso_page().expect("vdso page");

        assert_eq!(guard - tramp, l.page_size);
        assert_eq!(vvar - tramp, 2 * l.page_size);
        assert_eq!(vdso - vvar, l.page_size);

        for addr in [guard, vvar, vdso] {
            assert_eq!(addr % l.page_size, 0);
            assert_ne!(addr, tramp);
            assert!(l.vdso_reserved.contains_range(addr, l.page_size));
            assert!(!l.is_user_mappable(addr, l.page_size));
            assert!(l.overlaps_reserved(addr, l.page_size));
        }
        assert_ne!(guard, vvar);
        assert_ne!(guard, vdso);
        assert_ne!(vvar, vdso);
    }

    // A layout whose vdso_reserved window is too small returns None for pages that do not fit.
    let small = AddressSpaceLayout {
        vdso_reserved: AddressRange::new(
            ARM64_LAYOUT.sigreturn_trampoline_page,
            ARM64_LAYOUT.sigreturn_trampoline_page + 2 * ARM64_LAYOUT.page_size,
        ),
        ..ARM64_LAYOUT
    };
    assert!(small.vdso_guard_page().is_some());
    assert_eq!(small.vvar_page(), None);
    assert_eq!(small.vdso_page(), None);
}
