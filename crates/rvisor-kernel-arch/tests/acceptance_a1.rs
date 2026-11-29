#![forbid(unsafe_code)]

//! Acceptance tests for Package A1 (`rvisor-kernel-arch`, arm64).
//!
//! Fill in every test body against your crate API without dropping, renaming,
//! or weakening any required behaviour, then remove `#[ignore]`.

#[test]
#[ignore = "acceptance: G1 A1"]
fn a1_signal_frame_roundtrip_general_and_fp_state() {
    // Required behaviour:
    // Build a Linux arm64 rt_sigframe (siginfo_t + ucontext_t + sigcontext +
    // fpsimd_context with FPSIMD_MAGIC 0x46508001 + (0, 0) end marker) from
    // non-zero general registers, sp, pc, pstate (EL0t), tpidr_el0, sigset,
    // altstack, and non-zero FpState (v0..v31, fpsr, fpcr).
    // Assert 16-byte stack and mcontext alignment, then parse the frame back
    // and assert exact restoration of all registers, mask, altstack, and FpState.
    unimplemented!("A1: implement arm64 rt_sigframe build and parse with fpsimd_context");
}

#[test]
#[ignore = "acceptance: G1 A1"]
fn a1_signal_frame_rejects_or_sanitizes_privileged_pstate() {
    // Required behaviour:
    // Tamper with a built rt_sigframe's saved pstate to set EL1 mode bits,
    // AArch32 mode bit, DAIF interrupt mask bits, and architectural RES0 bits.
    // Assert parsing either returns an error or sanitizes pstate strictly to
    // safe EL0t user mode with only user condition flags preserved.
    unimplemented!("A1: validate/sanitize pstate during arm64 rt_sigreturn parse");
}

#[test]
#[ignore = "acceptance: G1 A1"]
fn a1_trampoline_bytes_encode_arm64_rt_sigreturn() {
    // Required behaviour:
    // Verify the exported arm64 trampoline machine code bytes encode
    // `mov x8, #139; svc #0` (8 bytes: 0xd2801168, 0xd4000001 little-endian),
    // fit inside ARM64_LAYOUT.sigreturn_trampoline_page, and pair with
    // ARM64_LAYOUT.sigreturn_trampoline_addr.
    unimplemented!("A1: export and verify arm64 signal-return trampoline bytes");
}

#[test]
#[ignore = "acceptance: G1 A1"]
fn a1_elf_and_auxv_initial_stack_layout() {
    // Required behaviour:
    // Validate arm64 ELF64 header helpers (EM_AARCH64, ELFCLASS64, ELFDATA2LSB)
    // and construct an initial guest stack image containing argc, argv, envp,
    // 16 random bytes (AT_RANDOM), and auxiliary vector entries (AT_PHDR,
    // AT_PHENT, AT_PHNUM, AT_PAGESZ=4096, AT_ENTRY, AT_RANDOM, AT_NULL).
    // Assert the resulting guest SP is 16-byte aligned and all pointers match.
    unimplemented!("A1: implement arm64 ELF64 constants and initial auxv stack builder");
}

#[test]
#[ignore = "acceptance: G1 A1"]
fn a1_syscall_table_matches_arm64_without_x86_legacy_numbers() {
    // Required behaviour:
    // Verify all arm64 syscall numbers used by G1 and core Linux match
    // uapi/asm-generic/unistd.h (dup3=24, openat=56, pipe2=59, write=64,
    // exit=93, exit_group=94, set_tid_address=96, nanosleep=101,
    // clock_gettime=113, rt_sigaction=134, rt_sigprocmask=135,
    // rt_sigreturn=139, getpid=172, brk=214, munmap=215, clone=220,
    // execve=221, mmap=222, mprotect=226) and verify syscall argument/return/
    // restart helpers preserve orig_x0 and rewind pc by 4 bytes.
    unimplemented!("A1: verify arm64 syscall constants and register restart helpers");
}
