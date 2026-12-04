use crate::x86_64::{FpState, eflags};

#[test]
fn eflags_sanitize_for_ptrace_allows_nt_and_strips_privileged_bits() {
    let current = eflags::DEFAULT_USER_EFLAGS | eflags::ID;
    let requested = eflags::CF
        | eflags::PF
        | eflags::AF
        | eflags::ZF
        | eflags::SF
        | eflags::TF
        | eflags::DF
        | eflags::OF
        | eflags::RF
        | eflags::AC
        | eflags::NT
        | eflags::IOPL
        | eflags::VM
        | eflags::VIF
        | eflags::VIP
        | (1u64 << 32);

    let sanitized = eflags::sanitize_for_ptrace(current, requested);

    // NT and all other PTRACE_MUTABLE_MASK bits are permitted.
    assert_ne!(sanitized & eflags::NT, 0);
    assert_eq!(
        sanitized & eflags::PTRACE_MUTABLE_MASK,
        eflags::PTRACE_MUTABLE_MASK
    );
    // IF, FIXED, and current's ID bit are enforced/preserved.
    assert_ne!(sanitized & eflags::IF, 0);
    assert_ne!(sanitized & eflags::FIXED, 0);
    assert_ne!(sanitized & eflags::ID, 0);
    // Privileged and reserved bits are strictly stripped.
    assert_eq!(
        sanitized & (eflags::IOPL | eflags::VM | eflags::VIF | eflags::VIP | (1u64 << 32)),
        0
    );

    // ID is preserved from `current` rather than taken from `requested`, and
    // IF | FIXED remain set even if `requested` tries to clear them.
    let stripped_id = eflags::sanitize_for_ptrace(0, eflags::ID);
    assert_eq!(stripped_id, eflags::IF | eflags::FIXED);
}

#[test]
fn fp_state_sanitize_mxcsr_with_zero_mask_falls_back_to_0xffbf() {
    let mut fp = FpState::default_user();
    fp.mxcsr = 0xffff_ffff;
    fp.mxcsr_mask = 0xffff_ffff;

    fp.sanitize_mxcsr_with_mask(0);
    assert_eq!(fp.mxcsr_mask, FpState::FALLBACK_MXCSR_MASK);
    assert_eq!(fp.mxcsr_mask, 0xffbf);
    assert_eq!(fp.mxcsr, 0xffbf);
    // Bit 6 (DAZ) and upper reserved bits 16..=31 are cleared under the 0xffbf fallback.
    assert_eq!(fp.mxcsr & (1 << 6), 0);
    assert_eq!(fp.mxcsr & 0xffff_0000, 0);

    // Non-zero host mask still strips upper reserved bits 16..=31.
    fp.mxcsr = 0xffff_ffff;
    fp.sanitize_mxcsr_with_mask(0xffff_1f80);
    assert_eq!(fp.mxcsr_mask, 0x1f80);
    assert_eq!(fp.mxcsr, 0x1f80);
}
