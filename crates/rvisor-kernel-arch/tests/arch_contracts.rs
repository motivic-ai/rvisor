#![forbid(unsafe_code)]

use core::mem::{align_of, size_of};
use rvisor_kernel_arch::Arch;
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, FpState, GeneralRegs, Regs, UserPtRegs};

#[test]
fn arm64_reg_layouts_match_linux_uapi() {
    // struct user_pt_regs: 31*8 + sp + pc + pstate = 272 bytes
    assert_eq!(size_of::<UserPtRegs>(), 272);
    // GeneralRegs: UserPtRegs (272) + tpidr_el0 (8) + orig_x0 (8) = 288 bytes, zero padding
    assert_eq!(size_of::<GeneralRegs>(), 288);
    // struct user_fpsimd_state: 32*16 + fpsr + fpcr + 8-byte align tail = 528 bytes
    assert_eq!(size_of::<FpState>(), 528);
    assert_eq!(align_of::<FpState>(), 16);
    // Regs lives in zero-padding task table rows: no implicit padding between general and fp
    assert_eq!(
        size_of::<Regs>(),
        size_of::<GeneralRegs>() + size_of::<FpState>()
    );
    assert_eq!(size_of::<Regs>(), 816);
    assert_eq!(align_of::<Regs>(), 16);

    let mut regs = Regs::default();
    Arm64::set_tls(&mut regs, 0x1234_5678_9ABC_DEF0);
    assert_eq!(Arm64::tls(&regs), 0x1234_5678_9ABC_DEF0);
    Arm64::set_ip(&mut regs, 0x40_0000);
    Arm64::set_sp(&mut regs, ARM64_LAYOUT.default_stack_top);
    assert_eq!(Arm64::ip(&regs), 0x40_0000);
    assert_eq!(Arm64::sp(&regs), ARM64_LAYOUT.default_stack_top);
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
