#![forbid(unsafe_code)]

//! Acceptance and contract tests for x86-64 architecture support and the shared
//! multi-arch ELF/auxv stack seam in `rvisor-kernel-arch`.

use core::mem::{align_of, offset_of, size_of};

use rvisor_kernel_abi::elf::{
    AT_BASE, AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_EXECFN, AT_GID, AT_NULL, AT_PAGESZ, AT_PHDR,
    AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM, AT_SECURE, AT_UID, ELF_MAGIC, ELFCLASS64,
    ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTORER, SA_SIGINFO, SEGV_MAPERR, SIGKILL, SIGSEGV, SIGSTOP,
    SIGTERM, SIGUSR1, SS_DISABLE, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::stack::{
    AuxvEntry, ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr, ElfError, InitialStackSpec,
    StackError, build_initial_stack, parse_elf64,
};
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, CpuFeatures, FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2,
    FPSTATE_TOTAL_SIZE, FXSAVE_FP_LAYOUT, FXSAVE_REGS_SIZE, FpState, FpxSwBytes, Regs, SigContext,
    UC_FP_XSTATE, UC_SIGCONTEXT_SS, UC_STRICT_RESTORE_SS, UContext, USER_CS, USER_DS, USER32_CS,
    USERTRAP_TABLE, UserRegs, X86_64, X86_64_LAYOUT, XFEATURE_MASK_FPSSE, XSAVE_XSTATE_BV_OFFSET,
    XSTATE_HEADER_SIZE, XSTATE_MIN_SIZE, XstateHeader, arch_prctl, build_rt_sigframe,
    build_rt_sigframe_xsave, eflags, is_canonical_user_addr, parse_rt_sigframe,
    parse_rt_sigframe_split, regset, rt_sigframe_max_size, sigframe_xstate_size, syscall,
    xsave_fp_layout, xsave_image_from_sigframe,
};
use rvisor_kernel_arch::{ActiveArch, Arch, ArchKind, FpStateLayout, SignalFrameError};

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}

fn read_cstr(buf: &[u8], base: u64, addr: u64) -> Vec<u8> {
    let start = (addr - base) as usize;
    let end = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .expect("NUL-terminated string");
    buf[start..start + end].to_vec()
}

#[test]
fn x86_64_rule_h2_layout_and_canonical_user_va_invariants() {
    let l = X86_64_LAYOUT;
    assert_eq!(X86_64::KIND, ArchKind::X86_64);
    assert_eq!(X86_64::ELF_MACHINE, EM_X86_64);
    assert_eq!(X86_64::PAGE_SIZE, 4096);
    assert_eq!(X86_64::SYSCALL_INSN_LEN, 2);
    assert_eq!(X86_64::RED_ZONE_SIZE, 128);
    assert_eq!(X86_64::PLATFORM_NAME, "x86_64");
    assert_eq!(X86_64::LAYOUT, X86_64_LAYOUT);

    assert_eq!(l.page_size, 4096);
    assert_eq!(l.low_reserved.start, 0x0);
    assert_eq!(l.low_reserved.end, 0x7_0000);
    assert_eq!(l.user_mappable.start, 0x7_0000);
    assert_eq!(USERTRAP_TABLE.start, 0x6_0000);
    assert_eq!(USERTRAP_TABLE.end, 0x7_0000);
    assert_eq!(l.user_mappable.end, 0x7eff_ffff_0000);
    assert_eq!(l.vdso_reserved.start, 0x7eff_ffff_0000);
    assert_eq!(l.vdso_reserved.end, 0x7f00_0000_0000);
    assert_eq!(l.sigreturn_trampoline_page, 0x7eff_ffff_0000);
    assert_eq!(l.sigreturn_trampoline_addr, 0x7eff_ffff_0000);
    assert_eq!(l.stub_reserved.start, 0x7f00_0000_0000);
    assert_eq!(l.stub_reserved.end, 0x0000_8000_0000_0000);
    assert_eq!(l.guest_max_addr, 0x7f00_0000_0000);
    assert_eq!(l.default_stack_top, 0x7eff_ff00_0000);
    assert_eq!(l.default_mmap_top, 0x7efe_0000_0000);
    assert_eq!(l.default_pie_base, 0x5555_5555_0000);

    // Trampoline sits in vdso_reserved, never in user_mappable.
    assert_eq!(l.sigreturn_trampoline_page % l.page_size, 0);
    assert!(
        l.vdso_reserved
            .contains_range(l.sigreturn_trampoline_page, l.page_size)
    );
    assert!(!l.is_user_mappable(l.sigreturn_trampoline_page, l.page_size));
    assert!(l.overlaps_reserved(l.sigreturn_trampoline_page, l.page_size));
    assert!(l.overlaps_reserved(0, l.page_size));
    assert!(l.overlaps_reserved(l.stub_reserved.start, l.page_size));

    // 47-bit canonical user VA boundary (NOT 48-bit).
    assert_eq!(CANONICAL_USER_MAX, 1u64 << 47);
    assert!(is_canonical_user_addr(0));
    assert!(is_canonical_user_addr(0x0000_7fff_ffff_ffff));
    assert!(!is_canonical_user_addr(0x0000_8000_0000_0000));
    assert!(!is_canonical_user_addr(0x0000_ffff_ffff_ffff));
    assert!(!is_canonical_user_addr(0xffff_8000_0000_0000));
    assert!(!is_canonical_user_addr(u64::MAX));
}

#[test]
fn x86_64_reg_and_fp_layouts_match_linux_uapi_with_zero_implicit_padding() {
    // Exact Linux struct user_regs_struct (216 bytes = 27 * 8).
    assert_eq!(size_of::<UserRegs>(), 216);
    assert_eq!(align_of::<UserRegs>(), 8);
    assert_eq!(offset_of!(UserRegs, r15), 0);
    assert_eq!(offset_of!(UserRegs, r14), 8);
    assert_eq!(offset_of!(UserRegs, r13), 16);
    assert_eq!(offset_of!(UserRegs, r12), 24);
    assert_eq!(offset_of!(UserRegs, rbp), 32);
    assert_eq!(offset_of!(UserRegs, rbx), 40);
    assert_eq!(offset_of!(UserRegs, r11), 48);
    assert_eq!(offset_of!(UserRegs, r10), 56);
    assert_eq!(offset_of!(UserRegs, r9), 64);
    assert_eq!(offset_of!(UserRegs, r8), 72);
    assert_eq!(offset_of!(UserRegs, rax), 80);
    assert_eq!(offset_of!(UserRegs, rcx), 88);
    assert_eq!(offset_of!(UserRegs, rdx), 96);
    assert_eq!(offset_of!(UserRegs, rsi), 104);
    assert_eq!(offset_of!(UserRegs, rdi), 112);
    assert_eq!(offset_of!(UserRegs, orig_rax), 120);
    assert_eq!(offset_of!(UserRegs, rip), 128);
    assert_eq!(offset_of!(UserRegs, cs), 136);
    assert_eq!(offset_of!(UserRegs, eflags), 144);
    assert_eq!(offset_of!(UserRegs, rsp), 152);
    assert_eq!(offset_of!(UserRegs, ss), 160);
    assert_eq!(offset_of!(UserRegs, fs_base), 168);
    assert_eq!(offset_of!(UserRegs, gs_base), 176);
    assert_eq!(offset_of!(UserRegs, ds), 184);
    assert_eq!(offset_of!(UserRegs, es), 192);
    assert_eq!(offset_of!(UserRegs, fs), 200);
    assert_eq!(offset_of!(UserRegs, gs), 208);

    // Exact 16-byte-aligned 512-byte FXSAVE area with zero implicit padding.
    assert_eq!(size_of::<FpState>(), 512);
    assert_eq!(align_of::<FpState>(), 16);
    assert_eq!(offset_of!(FpState, fcw), 0);
    assert_eq!(offset_of!(FpState, fsw), 2);
    assert_eq!(offset_of!(FpState, ftw), 4);
    assert_eq!(offset_of!(FpState, fop), 6);
    assert_eq!(offset_of!(FpState, rip), 8);
    assert_eq!(offset_of!(FpState, rdp), 16);
    assert_eq!(offset_of!(FpState, mxcsr), 24);
    assert_eq!(offset_of!(FpState, mxcsr_mask), 28);
    assert_eq!(offset_of!(FpState, st_space), 32);
    assert_eq!(offset_of!(FpState, xmm_space), 160);
    assert_eq!(offset_of!(FpState, _reserved), 416);
    assert_eq!(offset_of!(FpState, sw_reserved), 464);

    let fp_default = FpState::default_user();
    assert_eq!(fp_default.fcw, 0x037f);
    assert_eq!(fp_default.mxcsr, 0x1f80);
    assert_eq!(fp_default.mxcsr_mask, 0xffff);
    assert_eq!(
        FpState::from_le_bytes(&fp_default.to_le_bytes()),
        fp_default
    );

    // Regs carries general registers + TLS only (216 bytes, zero implicit padding);
    // FP/XSAVE state is stored separately per Issue #20.
    assert_eq!(size_of::<Regs>(), 216);
    assert_eq!(size_of::<Regs>(), size_of::<UserRegs>());
    assert_eq!(align_of::<Regs>(), 8);
    assert_eq!(size_of::<FpStateLayout>(), 16);
    assert_eq!(X86_64::DEFAULT_FP_LAYOUT, FXSAVE_FP_LAYOUT);
    assert_eq!(FXSAVE_FP_LAYOUT.size, 512);
    assert_eq!(FXSAVE_FP_LAYOUT.align, 16);
    assert_eq!(FXSAVE_FP_LAYOUT.feature_mask, XFEATURE_MASK_FPSSE);
    let avx512 = xsave_fp_layout(2688, 0xe7);
    assert_eq!(avx512.size, 2688);
    assert_eq!(avx512.align, 64);
    assert_eq!(avx512.feature_mask, 0xe7);

    // CpuFeatures: 72 bytes, zero implicit padding.
    assert_eq!(size_of::<CpuFeatures>(), 72);
    let base_cpu = CpuFeatures {
        leaf1_ecx: 0x0018_0201,
        leaf1_edx: 0x078b_fbff,
        xcr0: 0x7,
        phys_addr_bits: 46,
        virt_addr_bits: 48,
        clflush_size: 8,
        ..CpuFeatures::default()
    };
    let host_cpu = CpuFeatures {
        leaf1_ecx: 0x7ffa_3203,
        leaf1_edx: 0x178b_fbff,
        xcr0: 0xe7,
        phys_addr_bits: 48,
        virt_addr_bits: 48,
        clflush_size: 8,
        ..CpuFeatures::default()
    };
    assert!(host_cpu.is_superset_of(&base_cpu));
    assert!(!base_cpu.is_superset_of(&host_cpu));
    let mut future_base = base_cpu;
    future_base.reserved[0] = 1;
    assert!(!host_cpu.is_superset_of(&future_base));

    // Linux signal context structs.
    assert_eq!(size_of::<FpxSwBytes>(), 48);
    assert_eq!(size_of::<XstateHeader>(), 64);
    assert_eq!(XSTATE_HEADER_SIZE, 64);
    assert_eq!(XSTATE_MIN_SIZE, 576);
    assert_eq!(FPSTATE_TOTAL_SIZE, 580);
    assert_eq!(size_of::<SigContext>(), 256);
    assert_eq!(offset_of!(SigContext, cs), 144);
    assert_eq!(offset_of!(SigContext, gs), 146);
    assert_eq!(offset_of!(SigContext, fs), 148);
    assert_eq!(offset_of!(SigContext, ss), 150);
    assert_eq!(offset_of!(SigContext, cr2), 176);
    assert_eq!(offset_of!(SigContext, fpstate), 184);
    assert_eq!(size_of::<UContext>(), 304);
    assert_eq!(offset_of!(UContext, uc_stack), 16);
    assert_eq!(offset_of!(UContext, uc_mcontext), 40);
    assert_eq!(offset_of!(UContext, uc_sigmask), 296);

    // Segment selectors and Arch trait accessors.
    assert_eq!(USER_CS, 0x33);
    assert_eq!(USER_DS, 0x2b);
    assert_eq!(USER32_CS, 0x23);

    let mut regs = X86_64::init_user_regs(0x40_1000, X86_64_LAYOUT.default_stack_top);
    assert_eq!(X86_64::ip(&regs), 0x40_1000);
    assert_eq!(X86_64::sp(&regs), X86_64_LAYOUT.default_stack_top);
    assert_eq!(regs.cs, USER_CS);
    assert_eq!(regs.ss, USER_DS);
    assert_eq!(regs.eflags, eflags::DEFAULT_USER_EFLAGS);
    assert_eq!(regs.orig_rax, u64::MAX);

    regs.fs = 0x63;
    X86_64::set_tls(&mut regs, 0x7000_0000);
    assert_eq!(X86_64::tls(&regs), 0x7000_0000);
    assert_eq!(regs.fs, 0);

    regs.rdi = 10;
    regs.rsi = 20;
    regs.rdx = 30;
    regs.r10 = 40;
    regs.r8 = 50;
    regs.r9 = 60;
    assert_eq!(X86_64::syscall_args(&regs), [10, 20, 30, 40, 50, 60]);
}

#[test]
fn x86_64_trampoline_bytes_encode_rt_sigreturn() {
    // `movq $15, %rax` (48 c7 c0 0f 00 00 00); `syscall` (0f 05).
    assert_eq!(
        X86_64::SIGRETURN_TRAMPOLINE,
        &[0x48, 0xc7, 0xc0, 0x0f, 0x00, 0x00, 0x00, 0x0f, 0x05]
    );
    assert!(X86_64::SIGRETURN_TRAMPOLINE.len() <= X86_64::PAGE_SIZE as usize);
    assert_eq!(
        X86_64_LAYOUT.sigreturn_trampoline_addr,
        X86_64_LAYOUT.sigreturn_trampoline_page
    );

    // Arm64 trampoline bytes also exposed via the shared Arch trait.
    assert_eq!(
        Arm64::SIGRETURN_TRAMPOLINE,
        &[0x68, 0x11, 0x80, 0xd2, 0x01, 0x00, 0x00, 0xd4]
    );
}

#[test]
fn x86_64_syscall_numbers_constants_and_restart_helpers() {
    // Core syscalls verified against `/usr/include/x86_64-linux-gnu/asm/unistd_64.h`.
    assert_eq!(syscall::SYS_READ, 0);
    assert_eq!(syscall::SYS_WRITE, 1);
    assert_eq!(syscall::SYS_OPEN, 2);
    assert_eq!(syscall::SYS_CLOSE, 3);
    assert_eq!(syscall::SYS_STAT, 4);
    assert_eq!(syscall::SYS_FSTAT, 5);
    assert_eq!(syscall::SYS_LSTAT, 6);
    assert_eq!(syscall::SYS_POLL, 7);
    assert_eq!(syscall::SYS_LSEEK, 8);
    assert_eq!(syscall::SYS_MMAP, 9);
    assert_eq!(syscall::SYS_MPROTECT, 10);
    assert_eq!(syscall::SYS_MUNMAP, 11);
    assert_eq!(syscall::SYS_BRK, 12);
    assert_eq!(syscall::SYS_RT_SIGACTION, 13);
    assert_eq!(syscall::SYS_RT_SIGPROCMASK, 14);
    assert_eq!(syscall::SYS_RT_SIGRETURN, 15);
    assert_eq!(syscall::SYS_IOCTL, 16);
    assert_eq!(syscall::SYS_PREAD64, 17);
    assert_eq!(syscall::SYS_PWRITE64, 18);
    assert_eq!(syscall::SYS_ACCESS, 21);
    assert_eq!(syscall::SYS_PIPE, 22);
    assert_eq!(syscall::SYS_SELECT, 23);
    assert_eq!(syscall::SYS_DUP, 32);
    assert_eq!(syscall::SYS_DUP2, 33);
    assert_eq!(syscall::SYS_PAUSE, 34);
    assert_eq!(syscall::SYS_NANOSLEEP, 35);
    assert_eq!(syscall::SYS_ALARM, 37);
    assert_eq!(syscall::SYS_GETPID, 39);
    assert_eq!(syscall::SYS_CLONE, 56);
    assert_eq!(syscall::SYS_FORK, 57);
    assert_eq!(syscall::SYS_VFORK, 58);
    assert_eq!(syscall::SYS_EXECVE, 59);
    assert_eq!(syscall::SYS_EXIT, 60);
    assert_eq!(syscall::SYS_WAIT4, 61);
    assert_eq!(syscall::SYS_KILL, 62);
    assert_eq!(syscall::SYS_GETDENTS, 78);
    assert_eq!(syscall::SYS_RENAME, 82);
    assert_eq!(syscall::SYS_MKDIR, 83);
    assert_eq!(syscall::SYS_RMDIR, 84);
    assert_eq!(syscall::SYS_CREAT, 85);
    assert_eq!(syscall::SYS_LINK, 86);
    assert_eq!(syscall::SYS_UNLINK, 87);
    assert_eq!(syscall::SYS_SYMLINK, 88);
    assert_eq!(syscall::SYS_READLINK, 89);
    assert_eq!(syscall::SYS_CHMOD, 90);
    assert_eq!(syscall::SYS_CHOWN, 92);
    assert_eq!(syscall::SYS_LCHOWN, 94);
    assert_eq!(syscall::SYS_UTIME, 132);
    assert_eq!(syscall::SYS_ARCH_PRCTL, 158);
    assert_eq!(syscall::SYS_GETTID, 186);
    assert_eq!(syscall::SYS_TIME, 201);
    assert_eq!(syscall::SYS_FUTEX, 202);
    assert_eq!(syscall::SYS_EPOLL_CREATE, 213);
    assert_eq!(syscall::SYS_GETDENTS64, 217);
    assert_eq!(syscall::SYS_SET_TID_ADDRESS, 218);
    assert_eq!(syscall::SYS_RESTART_SYSCALL, 219);
    assert_eq!(syscall::SYS_CLOCK_GETTIME, 228);
    assert_eq!(syscall::SYS_EXIT_GROUP, 231);
    assert_eq!(syscall::SYS_EPOLL_WAIT, 232);
    assert_eq!(syscall::SYS_EPOLL_CTL, 233);
    assert_eq!(syscall::SYS_UTIMES, 235);
    assert_eq!(syscall::SYS_OPENAT, 257);
    assert_eq!(syscall::SYS_NEWFSTATAT, 262);
    assert_eq!(syscall::SYS_EPOLL_PWAIT, 281);
    assert_eq!(syscall::SYS_EPOLL_CREATE1, 291);
    assert_eq!(syscall::SYS_DUP3, 292);
    assert_eq!(syscall::SYS_PIPE2, 293);
    assert_eq!(syscall::SYS_RENAMEAT2, 316);
    assert_eq!(syscall::SYS_GETRANDOM, 318);
    assert_eq!(syscall::SYS_RSEQ, 334);
    assert_eq!(syscall::SYS_CLONE3, 435);

    // arch_prctl and regset constants.
    assert_eq!(arch_prctl::ARCH_SET_GS, 0x1001);
    assert_eq!(arch_prctl::ARCH_SET_FS, 0x1002);
    assert_eq!(arch_prctl::ARCH_GET_FS, 0x1003);
    assert_eq!(arch_prctl::ARCH_GET_GS, 0x1004);
    assert_eq!(arch_prctl::ARCH_GET_CPUID, 0x1011);
    assert_eq!(arch_prctl::ARCH_SET_CPUID, 0x1012);
    assert_eq!(regset::NT_PRSTATUS, 1);
    assert_eq!(regset::NT_PRFPREG, 2);
    assert_eq!(regset::NT_X86_XSTATE, 0x202);

    // Syscall restart helpers: simulate Linux PTRACE_SYSEMU entry state where
    // the kernel delivers `orig_rax = SYS_NANOSLEEP` and `rax = -ENOSYS` (-38).
    // `X86_64::save_syscall_restart_state` MUST NOT clobber `orig_rax` with `-ENOSYS`.
    let mut regs = X86_64::init_user_regs(0x40_2002, X86_64_LAYOUT.default_stack_top);
    regs.orig_rax = syscall::SYS_NANOSLEEP;
    regs.rax = Errno::ENOSYS.to_syscall_ret();
    X86_64::save_syscall_restart_state(&mut regs);
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_NANOSLEEP);

    // Non-ptrace backend helper (`UserRegs::save_orig_rax`) populates `orig_rax` from `rax`.
    let mut kvm_regs = X86_64::init_user_regs(0x40_2002, X86_64_LAYOUT.default_stack_top);
    kvm_regs.rax = syscall::SYS_GETPID;
    kvm_regs.save_orig_rax();
    assert_eq!(X86_64::syscall_nr(&kvm_regs), syscall::SYS_GETPID);

    X86_64::set_syscall_ret(&mut regs, Errno::ERESTARTSYS.to_syscall_ret());
    assert_eq!(
        X86_64::syscall_ret(&regs),
        Errno::ERESTARTSYS.to_syscall_ret()
    );
    assert_eq!(X86_64::syscall_nr(&regs), syscall::SYS_NANOSLEEP);

    X86_64::prepare_syscall_restart(&mut regs);
    assert_eq!(X86_64::ip(&regs), 0x40_2000);
    assert_eq!(regs.rax, syscall::SYS_NANOSLEEP);

    X86_64::set_ip(&mut regs, 0x40_3002);
    X86_64::prepare_restart_syscall_block(&mut regs);
    assert_eq!(X86_64::ip(&regs), 0x40_3000);
    assert_eq!(regs.rax, syscall::SYS_RESTART_SYSCALL);
}

#[test]
fn x86_64_signal_frame_roundtrip_normal_stack_red_zone_and_fp_state() {
    let orig_rsp = X86_64_LAYOUT.default_stack_top - 0x40;
    let mut orig = X86_64::init_user_regs(0x0000_5555_5555_1234, orig_rsp);
    orig.r8 = 0x0808_0808_0808_0808;
    orig.r9 = 0x0909_0909_0909_0909;
    orig.r10 = 0x1010_1010_1010_1010;
    orig.r11 = 0x1111_1111_1111_1111;
    orig.r12 = 0x1212_1212_1212_1212;
    orig.r13 = 0x1313_1313_1313_1313;
    orig.r14 = 0x1414_1414_1414_1414;
    orig.r15 = 0x1515_1515_1515_1515;
    orig.rdi = 0xaaaa_0001;
    orig.rsi = 0xaaaa_0002;
    orig.rbp = 0x7eff_feff_ff00;
    orig.rbx = 0xbbbb_0003;
    orig.rdx = 0xcccc_0004;
    orig.rax = 0xdddd_0005;
    orig.rcx = 0xeeee_0006;
    orig.fs_base = 0x7efe_0000_1000;
    orig.gs_base = 0x7efe_0000_2000;
    orig.eflags = eflags::DEFAULT_USER_EFLAGS
        | eflags::CF
        | eflags::ZF
        | eflags::OF
        | eflags::DF
        | eflags::TF
        | eflags::RF;

    let mut orig_fp = FpState::default_user();
    orig_fp.fcw = 0x027f;
    orig_fp.fsw = 0x3800;
    orig_fp.ftw = 0x00ff;
    orig_fp.fop = 0x0123;
    orig_fp.rip = 0x0000_5555_5555_1200;
    orig_fp.rdp = 0x0000_7eff_ff00_0000;
    orig_fp.mxcsr = 0x1f81;
    orig_fp.mxcsr_mask = 0xffff;
    for (i, slot) in orig_fp.st_space.iter_mut().enumerate() {
        slot[0] = 0x1111_0000_0000_0000 | (i as u64);
        slot[1] = 0x2222_0000_0000_0000 | (i as u64);
    }
    for (i, slot) in orig_fp.xmm_space.iter_mut().enumerate() {
        slot[0] = 0xaaaa_0000_0000_0000 | (i as u64);
        slot[1] = 0xbbbb_0000_0000_0000 | (i as u64);
    }

    let saved_mask = SigSet::of(SIGTERM).union(SigSet::of(SIGUSR1));
    let altstack = SignalStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };
    let fault_addr = 0x0000_1234_5678_9000;
    let info = SigInfo::fault(SIGSEGV, SEGV_MAPERR, fault_addr);

    // Case A: SA_RESTORER supplied by userspace.
    let action_with_restorer = KernelSigAction {
        handler: 0x0000_5555_5555_4000,
        flags: SA_SIGINFO | SA_RESTORER,
        restorer: 0x0000_5555_5555_5000,
        mask: SigSet::EMPTY,
    };
    let built = build_rt_sigframe(
        &orig,
        &orig_fp,
        &action_with_restorer,
        &info,
        saved_mask,
        altstack,
    )
    .expect("build_rt_sigframe with SA_RESTORER");

    // Red zone (128 bytes) below orig_rsp must remain completely untouched.
    assert!(built.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 <= orig_rsp - 128);

    // System V AMD64 ABI alignment invariants.
    assert_eq!((built.frame_sp + 8) % 16, 0);
    assert_eq!(built.ucontext_addr, built.frame_sp + 8);
    assert_eq!(built.ucontext_addr % 16, 0);
    assert_eq!(
        built.siginfo_addr,
        built.ucontext_addr + UContext::SIZE as u64
    );
    assert_eq!(built.fpstate_addr % 64, 0);

    // Verify pretcode, ucontext, siginfo, and _fpstate (`struct _xstate`) metadata in raw bytes.
    assert_eq!(read_u64_le(&built.bytes, 0), action_with_restorer.restorer);
    let uc = UContext::from_le_bytes(built.bytes[8..8 + UContext::SIZE].try_into().unwrap());
    assert_eq!(
        uc.uc_flags,
        UC_FP_XSTATE | UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS
    );
    assert_eq!(uc.uc_mcontext.cr2, fault_addr);
    assert_eq!(uc.uc_mcontext.fpstate, built.fpstate_addr);
    assert_eq!(uc.uc_sigmask, saved_mask);

    let fp_off = (built.fpstate_addr - built.frame_sp) as usize;
    let sw = FpxSwBytes::from_le_bytes(
        built.bytes[fp_off + FP_SW_FRAME_OFFSET..fp_off + FpState::FXSAVE_SIZE]
            .try_into()
            .unwrap(),
    );
    assert_eq!(sw.magic1, FP_XSTATE_MAGIC1);
    assert_eq!(sw.extended_size, FPSTATE_TOTAL_SIZE as u32);
    assert_eq!(sw.xfeatures, XFEATURE_MASK_FPSSE);
    assert_eq!(sw.xstate_size, XSTATE_MIN_SIZE as u32);
    let hdr = XstateHeader::from_le_bytes(
        built.bytes[fp_off + FpState::FXSAVE_SIZE..fp_off + XSTATE_MIN_SIZE]
            .try_into()
            .unwrap(),
    );
    assert_eq!(hdr.xfeatures, XFEATURE_MASK_FPSSE);
    assert_eq!(hdr.xcomp_bv, 0);
    assert_eq!(hdr.reserved, [0; 6]);
    assert_eq!(
        read_u32_le(&built.bytes, fp_off + XSTATE_MIN_SIZE),
        FP_XSTATE_MAGIC2
    );

    // Handler entry registers and reset FP state (preserving ds/es = 0 on 64-bit tasks).
    let h = &built.handler_regs;
    assert_eq!(h.rdi, SIGSEGV as u64);
    assert_eq!(h.rsi, built.siginfo_addr);
    assert_eq!(h.rdx, built.ucontext_addr);
    assert_eq!(h.rax, 0);
    assert_eq!(h.rip, action_with_restorer.handler);
    assert_eq!(h.rsp, built.frame_sp);
    assert_eq!(h.ds, 0);
    assert_eq!(h.es, 0);
    assert_eq!(h.eflags & (eflags::DF | eflags::TF | eflags::RF), 0);
    assert_ne!(h.eflags & eflags::IF, 0);
    assert_eq!(h.fs_base, orig.fs_base);
    assert_eq!(h.gs_base, orig.gs_base);
    assert_eq!(built.handler_fp, FpState::default_user());

    // Simulate `ret` popping pretcode: at rt_sigreturn entry, rsp == ucontext_addr.
    let restored = parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &built.bytes[8..])
        .expect("parse_rt_sigframe roundtrip");
    assert_eq!(restored.sigmask, saved_mask);
    assert_eq!(restored.altstack, altstack);
    assert_eq!(restored.regs, orig);
    assert_eq!(restored.fp, orig_fp);

    // User-sent SIGSEGV (si_code <= 0) must NOT leak (si_pid, si_uid) into cr2.
    let user_segv = SigInfo::fault(SIGSEGV, 0, 0x0000_03e8_0000_04d2);
    let built_user = build_rt_sigframe(
        &orig,
        &orig_fp,
        &action_with_restorer,
        &user_segv,
        saved_mask,
        altstack,
    )
    .expect("user-sent SIGSEGV");
    let uc_user =
        UContext::from_le_bytes(built_user.bytes[8..8 + UContext::SIZE].try_into().unwrap());
    assert_eq!(uc_user.uc_mcontext.cr2, 0);

    // Case B: No SA_RESTORER -> pretcode points to Rule H2 trampoline address.
    let action_no_restorer = KernelSigAction {
        handler: 0x0000_5555_5555_4000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let built_tramp = build_rt_sigframe(
        &orig,
        &orig_fp,
        &action_no_restorer,
        &info,
        saved_mask,
        altstack,
    )
    .expect("build_rt_sigframe without SA_RESTORER");
    assert_eq!(
        read_u64_le(&built_tramp.bytes, 0),
        X86_64_LAYOUT.sigreturn_trampoline_addr
    );
}

/// An AVX-512 host's standard-format image (AMD Zen 4/5 offsets): AVX at 576, opmask at
/// 832, ZMM_Hi256 at 896, Hi16_ZMM at 1408..2432; every byte from `fill`.
fn avx512_image(fill: u8) -> Vec<u8> {
    let mut image = vec![fill; 2432];
    image[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE].fill(0);
    image[XSAVE_XSTATE_BV_OFFSET..XSTATE_MIN_SIZE].fill(0);
    image[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
        .copy_from_slice(&0xe7u64.to_le_bytes());
    image[24..28].copy_from_slice(&0x1f80u32.to_le_bytes());
    image[28..32].copy_from_slice(&0xffffu32.to_le_bytes()); // mxcsr_mask as parsing normalises it
    image
}

#[test]
fn x86_64_xsave_signal_frame_carries_the_whole_image_and_restores_as_linux() {
    let regs = X86_64::init_user_regs(0x40_1000, X86_64_LAYOUT.default_stack_top - 0x100);
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_SIGINFO | SA_RESTORER,
        restorer: 0x40_3000,
        mask: SigSet::EMPTY,
    };
    let info = SigInfo {
        signo: SIGUSR1,
        ..SigInfo::default()
    };
    let no_alt = SignalStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };
    let layout = xsave_fp_layout(2432, 0xe7);
    assert_eq!(sigframe_xstate_size(layout), 2432);
    assert_eq!(sigframe_xstate_size(FXSAVE_FP_LAYOUT), XSTATE_MIN_SIZE);
    let image = avx512_image(0x5a);
    let built = build_rt_sigframe_xsave(&regs, &image, 0xe7, &action, &info, SigSet::EMPTY, no_alt)
        .expect("build_rt_sigframe_xsave");
    assert_eq!(built.fpstate_addr % 64, 0);
    assert!(built.fpstate_addr + 2432 + 4 <= regs.rsp - 128);
    let uc = UContext::from_le_bytes(built.bytes[8..8 + UContext::SIZE].try_into().unwrap());
    assert_ne!(uc.uc_flags & UC_FP_XSTATE, 0);
    assert_eq!(uc.uc_mcontext.fpstate, built.fpstate_addr);
    let off = (built.fpstate_addr - built.frame_sp) as usize;
    let fp = &built.bytes[off..off + 2432 + 4];
    let sw = FpxSwBytes::from_le_bytes(
        fp[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE]
            .try_into()
            .unwrap(),
    );
    assert_eq!(
        (sw.magic1, sw.extended_size, sw.xfeatures, sw.xstate_size),
        (FP_XSTATE_MAGIC1, 2436, 0xe7, 2432)
    );
    assert_eq!(read_u32_le(fp, 2432), FP_XSTATE_MAGIC2);
    assert_eq!(&fp[..FP_SW_FRAME_OFFSET], &image[..FP_SW_FRAME_OFFSET]);
    assert_eq!(
        &fp[FpState::FXSAVE_SIZE..2432],
        &image[FpState::FXSAVE_SIZE..]
    );

    // rt_sigreturn: the image comes back whole.
    let restored = parse_rt_sigframe_split(
        &built.handler_regs,
        &built.bytes[8..8 + UContext::SIZE],
        Some(fp),
    )
    .expect("parse_rt_sigframe_split");
    assert_eq!(restored.regs, regs);
    let back = xsave_image_from_sigframe(Some(fp), &restored.fp, layout);
    assert_eq!(&back[..FXSAVE_REGS_SIZE], &image[..FXSAVE_REGS_SIZE]);
    assert_eq!(&back[XSTATE_MIN_SIZE..], &image[XSTATE_MIN_SIZE..]);
    assert_eq!(read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET), 0xe7);

    // A handler that clears a component's bit gets it initialised, as XRSTOR does.
    let mut edited = fp.to_vec();
    edited[XSAVE_XSTATE_BV_OFFSET] = 0xe3; // AVX cleared
    let back = xsave_image_from_sigframe(Some(&edited), &restored.fp, layout);
    assert_eq!(read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET), 0xe3);

    // `_fpx_sw_bytes.xfeatures` limits what is restored.
    let mut narrow = fp.to_vec();
    narrow[FP_SW_FRAME_OFFSET + 8..FP_SW_FRAME_OFFSET + 16].copy_from_slice(&0x7u64.to_le_bytes());
    let back = xsave_image_from_sigframe(Some(&narrow), &restored.fp, layout);
    assert_eq!(read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET), 0x7);

    // A frame from a host with more state (xstate_size above this host's): x87 and SSE only.
    let small = xsave_fp_layout(832, 0x7);
    let back = xsave_image_from_sigframe(Some(fp), &restored.fp, small);
    assert_eq!(back.len(), 832);
    assert_eq!(
        read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET),
        XFEATURE_MASK_FPSSE
    );
    assert!(back[XSTATE_MIN_SIZE..].iter().all(|&b| b == 0));
    assert_eq!(&back[..FXSAVE_REGS_SIZE], &image[..FXSAVE_REGS_SIZE]);

    // A frame from a host with less state restores what it has and initialises the rest.
    let avx_only = {
        let mut f = image[..832].to_vec();
        f[XSAVE_XSTATE_BV_OFFSET..XSAVE_XSTATE_BV_OFFSET + 8]
            .copy_from_slice(&0x7u64.to_le_bytes());
        let built = build_rt_sigframe_xsave(&regs, &f, 0x7, &action, &info, SigSet::EMPTY, no_alt)
            .expect("AVX-only frame");
        let off = (built.fpstate_addr - built.frame_sp) as usize;
        built.bytes[off..off + 836].to_vec()
    };
    let back = xsave_image_from_sigframe(Some(&avx_only), &restored.fp, layout);
    assert_eq!(back.len(), 2432);
    assert_eq!(read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET), 0x7);
    assert_eq!(&back[XSTATE_MIN_SIZE..832], &image[XSTATE_MIN_SIZE..832]);
    assert!(back[832..].iter().all(|&b| b == 0));

    // No FP_XSTATE_MAGIC1 (an FXSAVE-only frame) or no fpstate at all: x87 and SSE only.
    let mut fx_only = fp[..FpState::FXSAVE_SIZE].to_vec();
    fx_only[FP_SW_FRAME_OFFSET..].fill(0);
    let back = xsave_image_from_sigframe(Some(&fx_only), &restored.fp, layout);
    assert_eq!(
        read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET),
        XFEATURE_MASK_FPSSE
    );
    assert!(back[XSTATE_MIN_SIZE..].iter().all(|&b| b == 0));
    let back = xsave_image_from_sigframe(None, &restored.fp, layout);
    assert_eq!(
        read_u64_le(&back, XSAVE_XSTATE_BV_OFFSET),
        XFEATURE_MASK_FPSSE
    );

    // An image shorter than the header is not a frame.
    assert_eq!(
        build_rt_sigframe_xsave(
            &regs,
            &image[..512],
            0x3,
            &action,
            &info,
            SigSet::EMPTY,
            no_alt
        ),
        Err(SignalFrameError::InvalidFpState)
    );
}

#[test]
fn x86_64_xsave_frame_fits_an_altstack_of_rt_sigframe_max_size_at_any_alignment() {
    let regs = X86_64::init_user_regs(0x40_1000, X86_64_LAYOUT.default_stack_top - 0x100);
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_ONSTACK | SA_RESTORER,
        restorer: 0x40_3000,
        mask: SigSet::EMPTY,
    };
    let info = SigInfo {
        signo: SIGUSR1,
        ..SigInfo::default()
    };
    let image = avx512_image(0);
    for skew in (0..128).step_by(8) {
        let size = rt_sigframe_max_size(image.len());
        let altstack = SignalStack {
            sp: 0x0000_7efe_1000_0000 + skew,
            flags: 0,
            _pad: 0,
            size,
        };
        let built =
            build_rt_sigframe_xsave(&regs, &image, 0xe7, &action, &info, SigSet::EMPTY, altstack)
                .unwrap_or_else(|e| panic!("skew {skew}: {e:?}"));
        assert!(built.frame_sp >= altstack.sp, "skew {skew}");
        assert!(built.fpstate_addr + image.len() as u64 + 4 <= altstack.sp + size);
    }
}

#[test]
fn x86_64_signal_frame_altstack_skips_red_zone_and_detects_overflow() {
    let orig = X86_64::init_user_regs(0x40_1000, X86_64_LAYOUT.default_stack_top - 0x100);
    let orig_fp = FpState::default_user();
    let alt_base = 0x0000_7efe_1000_0000;
    let alt_size = 4096;
    let alt_top = alt_base + alt_size;
    let altstack = SignalStack {
        sp: alt_base,
        flags: 0,
        _pad: 0,
        size: alt_size,
    };
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_ONSTACK | SA_RESTORER,
        restorer: 0x40_3000,
        mask: SigSet::EMPTY,
    };
    let info = SigInfo {
        signo: SIGUSR1,
        ..SigInfo::default()
    };

    // First delivery switches to top of altstack: must NOT subtract 128-byte red zone.
    let first = build_rt_sigframe(&orig, &orig_fp, &action, &info, SigSet::EMPTY, altstack)
        .expect("first altstack delivery");
    assert!(first.frame_sp >= alt_base);
    assert!(first.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 <= alt_top);
    assert!(
        first.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 > alt_top - 128,
        "fresh altstack delivery should not waste 128-byte red zone"
    );
    assert_eq!((first.frame_sp + 8) % 16, 0);

    // Nested delivery while already running on altstack MUST respect the 128-byte red zone.
    let nested = build_rt_sigframe(
        &first.handler_regs,
        &first.handler_fp,
        &action,
        &info,
        SigSet::EMPTY,
        altstack,
    )
    .expect("nested altstack delivery");
    assert!(nested.frame_sp >= alt_base);
    assert!(nested.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 <= first.frame_sp - 128);

    // Too-small altstack overflows cleanly.
    let tiny_alt = SignalStack {
        sp: alt_base,
        flags: 0,
        _pad: 0,
        size: 512,
    };
    assert_eq!(
        build_rt_sigframe(&orig, &orig_fp, &action, &info, SigSet::EMPTY, tiny_alt),
        Err(SignalFrameError::AltStackTooSmall)
    );

    // Boundary edge case 1 (Finding #4): when SA_ONSTACK is NOT set and rsp == alt_end,
    // the 128-byte red zone MUST still be preserved (not skipped).
    let no_onstack = KernelSigAction {
        flags: SA_RESTORER,
        ..action
    };
    let mut at_alt_top = orig;
    at_alt_top.rsp = alt_top;
    let at_top_frame = build_rt_sigframe(
        &at_alt_top,
        &orig_fp,
        &no_onstack,
        &info,
        SigSet::EMPTY,
        altstack,
    )
    .expect("rsp == alt_end without SA_ONSTACK");
    assert!(
        at_top_frame.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 <= alt_top - 128,
        "must preserve 128-byte red zone when not switching onto a fresh altstack"
    );

    // Boundary edge case 2 (Finding #4): normal stack sitting directly below altstack with
    // rsp == alt_base is NOT on the altstack (`on_sig_stack` is `(sp, sp + size]`), so
    // normal-stack delivery below `alt_base` must succeed without false AltStackTooSmall.
    let mut below_alt = orig;
    below_alt.rsp = alt_base;
    let below_frame = build_rt_sigframe(
        &below_alt,
        &orig_fp,
        &no_onstack,
        &info,
        SigSet::EMPTY,
        altstack,
    )
    .expect("normal stack at rsp == alt_base must not falsely trigger altstack overflow");
    assert!(below_frame.fpstate_addr + FPSTATE_TOTAL_SIZE as u64 <= alt_base - 128);
}

#[test]
fn x86_64_signal_frame_security_sanitization_and_tampering_rejection() {
    let orig = X86_64::init_user_regs(0x40_1000, X86_64_LAYOUT.default_stack_top - 0x200);
    let orig_fp = FpState::default_user();
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_RESTORER,
        restorer: 0x40_3000,
        mask: SigSet::EMPTY,
    };
    let info = SigInfo {
        signo: SIGTERM,
        ..SigInfo::default()
    };
    let altstack = SignalStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };
    let built = build_rt_sigframe(&orig, &orig_fp, &action, &info, SigSet::EMPTY, altstack)
        .expect("build baseline frame");
    let uc_slice = &built.bytes[8..];

    // 1. Tamper eflags (clear IF, set IOPL/NT/VM/VIF/VIP/ID/reserved), cs/ss (ring 0), sigmask (SIGKILL|SIGSTOP).
    let mut tampered = uc_slice.to_vec();
    let mut uc = UContext::from_le_bytes(tampered[..UContext::SIZE].try_into().unwrap());
    uc.uc_mcontext.eflags = eflags::CF
        | eflags::ZF
        | eflags::IOPL
        | eflags::NT
        | eflags::VM
        | eflags::VIF
        | eflags::VIP
        | eflags::ID
        | 0xffff_ffff_0000_0000;
    uc.uc_mcontext.cs = 0x08; // ring 0 kernel CS
    uc.uc_mcontext.ss = 0x10; // ring 0 kernel SS
    uc.uc_sigmask = SigSet::of(SIGKILL)
        .union(SigSet::of(SIGSTOP))
        .union(SigSet::of(SIGTERM));
    tampered[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());

    let restored = parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &tampered)
        .expect("sanitized restore succeeds");
    assert_eq!(
        restored.regs.eflags,
        eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::ZF
    );
    assert_eq!(restored.regs.cs, USER_CS);
    assert_eq!(restored.regs.ss, USER_DS);
    assert!(!restored.sigmask.contains(SIGKILL));
    assert!(!restored.sigmask.contains(SIGSTOP));
    assert!(restored.sigmask.contains(SIGTERM));

    // 2. Non-canonical AND stub_reserved rip/rsp are rejected.
    for bad_addr in [
        X86_64_LAYOUT.stub_reserved.start,
        0x0000_8000_0000_0000u64,
        0xffff_ffff_8100_0000u64,
    ] {
        let mut bad_rip = uc_slice.to_vec();
        let mut uc = UContext::from_le_bytes(bad_rip[..UContext::SIZE].try_into().unwrap());
        uc.uc_mcontext.rip = bad_addr;
        bad_rip[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_rip),
            Err(SignalFrameError::InvalidAddress(bad_addr))
        );

        let mut bad_rsp = uc_slice.to_vec();
        let mut uc = UContext::from_le_bytes(bad_rsp[..UContext::SIZE].try_into().unwrap());
        uc.uc_mcontext.rsp = bad_addr;
        bad_rsp[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_rsp),
            Err(SignalFrameError::InvalidAddress(bad_addr))
        );
    }

    // 3. Non-canonical or misaligned fpstate pointer rejected.
    {
        let mut bad_fp_ptr = uc_slice.to_vec();
        let mut uc = UContext::from_le_bytes(bad_fp_ptr[..UContext::SIZE].try_into().unwrap());
        uc.uc_mcontext.fpstate = 0xffff_8000_0000_0000;
        bad_fp_ptr[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_fp_ptr),
            Err(SignalFrameError::InvalidAddress(0xffff_8000_0000_0000))
        );

        let mut unaligned_fp_ptr = uc_slice.to_vec();
        let mut uc =
            UContext::from_le_bytes(unaligned_fp_ptr[..UContext::SIZE].try_into().unwrap());
        uc.uc_mcontext.fpstate = built.fpstate_addr + 1;
        unaligned_fp_ptr[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &unaligned_fp_ptr),
            Err(SignalFrameError::Misaligned {
                addr: built.fpstate_addr + 1,
                align: 16,
            })
        );
    }

    // 4. Corrupted FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2, xstate_size < 576, or non-zero xcomp_bv rejected.
    let fp_off = (built.fpstate_addr - built.ucontext_addr) as usize;
    {
        let mut bad_m1 = uc_slice.to_vec();
        bad_m1[fp_off + FP_SW_FRAME_OFFSET..fp_off + FP_SW_FRAME_OFFSET + 4]
            .copy_from_slice(&0xdead_beefu32.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_m1),
            Err(SignalFrameError::InvalidFpState)
        );

        let mut bad_m2 = uc_slice.to_vec();
        bad_m2[fp_off + XSTATE_MIN_SIZE..fp_off + FPSTATE_TOTAL_SIZE]
            .copy_from_slice(&0xbad0_f00du32.to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_m2),
            Err(SignalFrameError::InvalidFpState)
        );

        // xstate_size = 512 (missing 64-byte xstate_hdr) must be rejected.
        let mut bad_xs = uc_slice.to_vec();
        bad_xs[fp_off + FP_SW_FRAME_OFFSET + 16..fp_off + FP_SW_FRAME_OFFSET + 20]
            .copy_from_slice(&(FpState::FXSAVE_SIZE as u32).to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_xs),
            Err(SignalFrameError::InvalidFpState)
        );

        // Non-zero xcomp_bv in xstate_hdr (bytes 520..528) must be rejected.
        let mut bad_xcomp = uc_slice.to_vec();
        bad_xcomp[fp_off + FpState::FXSAVE_SIZE + 8..fp_off + FpState::FXSAVE_SIZE + 16]
            .copy_from_slice(&(1u64 << 63).to_le_bytes());
        assert_eq!(
            parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_xcomp),
            Err(SignalFrameError::InvalidFpState)
        );
    }

    // 5. Reserved MXCSR bits are stripped without trusting untrusted guest mxcsr_mask.
    {
        let mut bad_mxcsr = uc_slice.to_vec();
        bad_mxcsr[fp_off + 24..fp_off + 28].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        bad_mxcsr[fp_off + 28..fp_off + 32].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        let res = parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_mxcsr)
            .expect("mxcsr sanitized");
        assert_eq!(res.fp.mxcsr, 0xffff);
        assert_eq!(res.fp.mxcsr_mask, 0xffff);

        // Untrusted guest mxcsr_mask = 0x0001 must NOT zero out guest's valid mxcsr = 0x1f80.
        bad_mxcsr[fp_off + 24..fp_off + 28].copy_from_slice(&0x1f80u32.to_le_bytes());
        bad_mxcsr[fp_off + 28..fp_off + 32].copy_from_slice(&0x0001u32.to_le_bytes());
        let res = parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &bad_mxcsr)
            .expect("untrusted guest mxcsr_mask ignored");
        assert_eq!(res.fp.mxcsr, 0x1f80);
        assert_eq!(res.fp.mxcsr_mask, FpState::DEFAULT_MXCSR_MASK);

        // Explicit host_mxcsr_mask == 0 uses Intel SDM fallback 0xffbf.
        let mut fp_fallback = FpState::default_user();
        fp_fallback.mxcsr = 0xffff_ffff;
        fp_fallback.sanitize_mxcsr_with_mask(0);
        assert_eq!(fp_fallback.mxcsr, FpState::FALLBACK_MXCSR_MASK);
        assert_eq!(fp_fallback.mxcsr_mask, FpState::FALLBACK_MXCSR_MASK);
    }

    // 6. Null fpstate pointer resets FPU state cleanly.
    {
        let mut null_fp = uc_slice.to_vec();
        let mut uc = UContext::from_le_bytes(null_fp[..UContext::SIZE].try_into().unwrap());
        uc.uc_mcontext.fpstate = 0;
        null_fp[..UContext::SIZE].copy_from_slice(&uc.to_le_bytes());
        let res = parse_rt_sigframe(&built.handler_regs, built.ucontext_addr, &null_fp)
            .expect("null fpstate restores default user FPU");
        assert_eq!(res.fp, FpState::default_user());
    }

    // 7. Split parse handles legacy FXSAVE frame (magic1 == 0) and relocated fpstate buffers.
    {
        let mut legacy_fp = FpState::default_user();
        legacy_fp.xmm_space[3] = [0x1122_3344_5566_7788, 0x99aa_bbcc_ddee_ff00];
        let legacy_bytes = legacy_fp.to_le_bytes(); // magic1 == 0 in bytes 464..468
        let res = parse_rt_sigframe_split(
            &built.handler_regs,
            &uc_slice[..UContext::SIZE],
            Some(&legacy_bytes),
        )
        .expect("legacy FXSAVE frame without xstate magic restores cleanly");
        assert_eq!(res.fp, legacy_fp);
    }

    // 8. ptrace eflags sanitization allows PTRACE_MUTABLE_MASK (including NT) but never IOPL/VM/VIF/VIP or clearing IF.
    let ptrace_flags = eflags::sanitize_for_ptrace(
        eflags::DEFAULT_USER_EFLAGS,
        eflags::CF
            | eflags::TF
            | eflags::NT
            | eflags::IOPL
            | eflags::VM
            | eflags::VIF
            | eflags::VIP,
    );
    assert_eq!(
        ptrace_flags,
        eflags::DEFAULT_USER_EFLAGS | eflags::CF | eflags::TF | eflags::NT
    );
}

fn make_test_elf(machine: u16, e_type: u16, vaddr: u64) -> Vec<u8> {
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[4] = ELFCLASS64;
    e_ident[5] = ELFDATA2LSB;
    e_ident[6] = EV_CURRENT;

    let hdr = Elf64Ehdr {
        e_ident,
        e_type,
        e_machine: machine,
        e_version: u32::from(EV_CURRENT),
        e_entry: vaddr + 0x100,
        e_phoff: ELF64_EHDR_SIZE as u64,
        e_shoff: 0,
        e_flags: 0,
        e_ehsize: ELF64_EHDR_SIZE as u16,
        e_phentsize: ELF64_PHDR_SIZE as u16,
        e_phnum: 1,
        e_shentsize: 0,
        e_shnum: 0,
        e_shstrndx: 0,
    };
    let phdr = Elf64Phdr {
        p_type: PT_LOAD,
        p_flags: PF_R | PF_X,
        p_offset: 0,
        p_vaddr: vaddr,
        p_paddr: vaddr,
        p_filesz: 256,
        p_memsz: 4096,
        p_align: 4096,
    };

    let mut image = vec![0u8; 256];
    image[0..ELF64_EHDR_SIZE].copy_from_slice(&hdr.to_bytes());
    image[ELF64_EHDR_SIZE..ELF64_EHDR_SIZE + ELF64_PHDR_SIZE].copy_from_slice(&phdr.to_bytes());
    image
}

#[test]
fn shared_elf64_validation_and_initial_stack_builder_for_x86_64_and_arm64() {
    // Valid x86-64 ET_EXEC and arm64 ET_DYN images.
    let x86_elf = make_test_elf(EM_X86_64, ET_EXEC, 0x0040_0000);
    let parsed_x86 = parse_elf64::<X86_64>(&x86_elf).expect("parse x86-64 ELF");
    assert_eq!(parsed_x86.phdrs.len(), 1);
    assert_eq!(parsed_x86.phdrs[0].p_vaddr, 0x0040_0000);
    assert_eq!(
        parsed_x86.phdrs[0]
            .validate_mapped_range_for::<X86_64>(0, 0)
            .expect("x86-64 ET_EXEC range"),
        0x0040_0000..0x0040_1000
    );
    assert_eq!(
        parse_elf64::<Arm64>(&x86_elf),
        Err(ElfError::MachineMismatch {
            expected: EM_AARCH64,
            actual: EM_X86_64,
        })
    );

    let arm_elf = make_test_elf(EM_AARCH64, ET_DYN, 0);
    let parsed_arm = parse_elf64::<Arm64>(&arm_elf).expect("parse arm64 PIE ELF");
    assert_eq!(
        parsed_arm.phdrs[0]
            .validate_mapped_range_for::<Arm64>(0, ARM64_LAYOUT.default_pie_base)
            .expect("PIE base inside user_mappable"),
        ARM64_LAYOUT.default_pie_base..(ARM64_LAYOUT.default_pie_base + 4096)
    );
    // Misaligned PIE load_base must be rejected.
    assert_eq!(
        parsed_arm.phdrs[0]
            .validate_mapped_range_for::<Arm64>(0, ARM64_LAYOUT.default_pie_base + 8),
        Err(ElfError::InvalidProgramHeader { index: 0 })
    );

    // Reject ET_EXEC overlapping low_reserved or vdso_reserved.
    let bad_low = make_test_elf(EM_X86_64, ET_EXEC, 0x1000);
    let parsed_low = parse_elf64::<X86_64>(&bad_low).unwrap();
    assert_eq!(
        parsed_low.phdrs[0].validate_mapped_range_for::<X86_64>(0, 0),
        Err(ElfError::InvalidProgramHeader { index: 0 })
    );

    let bad_tramp = make_test_elf(EM_X86_64, ET_EXEC, X86_64_LAYOUT.sigreturn_trampoline_page);
    let parsed_tramp = parse_elf64::<X86_64>(&bad_tramp).unwrap();
    assert_eq!(
        parsed_tramp.phdrs[0].validate_mapped_range_for::<X86_64>(0, 0),
        Err(ElfError::InvalidProgramHeader { index: 0 })
    );

    // Initial stack builder for both X86_64 and Arm64 across all odd/even (argc, envc) parities.
    let random = *b"0123456789abcdef";
    let all_argv: [&[u8]; 3] = [b"/bin/spinloop", b"--flag", b"42"];
    let all_envp: [&[u8]; 2] = [b"PATH=/bin", b"HOME=/"];
    let auxv_in = [
        AuxvEntry::new(AT_PHDR, 0x40_0040),
        AuxvEntry::new(AT_PHENT, 56),
        AuxvEntry::new(AT_PHNUM, 4),
        AuxvEntry::new(AT_ENTRY, 0x40_1000),
        AuxvEntry::new(AT_UID, 1000),
        AuxvEntry::new(AT_EUID, 1000),
        AuxvEntry::new(AT_GID, 1001),
        AuxvEntry::new(AT_EGID, 1001),
        AuxvEntry::new(AT_SECURE, 0),
        AuxvEntry::new(AT_CLKTCK, 100),
        AuxvEntry::new(AT_BASE, 0x7efe_1000_0000),
    ];

    for is_x86 in [true, false] {
        let stack_top = if is_x86 {
            X86_64_LAYOUT.default_stack_top
        } else {
            ARM64_LAYOUT.default_stack_top
        };
        for &(argc, envc) in &[(0usize, 0usize), (1, 0), (2, 0), (3, 2), (2, 2)] {
            let argv_list = &all_argv[..argc];
            let envp_list = &all_envp[..envc];
            let spec = InitialStackSpec {
                stack_top,
                argv: argv_list,
                envp: envp_list,
                execfn: Some(b"/usr/bin/spinloop"),
                random,
                auxv: &auxv_in,
            };
            let stack = if is_x86 {
                build_initial_stack::<X86_64>(&spec).expect("x86_64 stack")
            } else {
                build_initial_stack::<Arm64>(&spec).expect("arm64 stack")
            };

            assert_eq!(
                stack.sp % 16,
                0,
                "SP misaligned for argc={argc}, envc={envc}, is_x86={is_x86}"
            );
            assert_eq!(stack.sp + stack.bytes.len() as u64, stack_top);
            assert_eq!(stack.random_addr % 16, 0);

            // Parse back argc, argv, envp, and auxv directly from the raw stack image.
            let mut cursor = 0usize;
            assert_eq!(read_u64_le(&stack.bytes, cursor), argc as u64);
            cursor += 8;

            for expected in argv_list {
                let ptr = read_u64_le(&stack.bytes, cursor);
                cursor += 8;
                assert_eq!(read_cstr(&stack.bytes, stack.sp, ptr), *expected);
            }
            assert_eq!(read_u64_le(&stack.bytes, cursor), 0); // argv NULL terminator
            cursor += 8;

            for expected in envp_list {
                let ptr = read_u64_le(&stack.bytes, cursor);
                cursor += 8;
                assert_eq!(read_cstr(&stack.bytes, stack.sp, ptr), *expected);
            }
            assert_eq!(read_u64_le(&stack.bytes, cursor), 0); // envp NULL terminator
            cursor += 8;

            let mut seen = Vec::new();
            loop {
                let key = read_u64_le(&stack.bytes, cursor);
                let val = read_u64_le(&stack.bytes, cursor + 8);
                cursor += 16;
                seen.push((key, val));
                if key == AT_NULL {
                    assert_eq!(val, 0);
                    break;
                }
            }
            assert!(
                stack.sp + cursor as u64 <= stack.random_addr,
                "table must not overlap payload area"
            );

            let lookup = |k: u64| seen.iter().find(|&&(key, _)| key == k).map(|&(_, v)| v);
            assert_eq!(lookup(AT_PHDR), Some(0x40_0040));
            assert_eq!(lookup(AT_PHENT), Some(56));
            assert_eq!(lookup(AT_PHNUM), Some(4));
            assert_eq!(lookup(AT_PAGESZ), Some(4096));
            assert_eq!(lookup(AT_ENTRY), Some(0x40_1000));
            assert_eq!(lookup(AT_UID), Some(1000));
            assert_eq!(lookup(AT_EUID), Some(1000));
            assert_eq!(lookup(AT_GID), Some(1001));
            assert_eq!(lookup(AT_EGID), Some(1001));
            assert_eq!(lookup(AT_SECURE), Some(0));
            assert_eq!(lookup(AT_CLKTCK), Some(100));
            assert_eq!(lookup(AT_BASE), Some(0x7efe_1000_0000));

            let plat_ptr = lookup(AT_PLATFORM).expect("AT_PLATFORM");
            let expected_plat = if is_x86 {
                b"x86_64".as_slice()
            } else {
                b"aarch64".as_slice()
            };
            assert_eq!(read_cstr(&stack.bytes, stack.sp, plat_ptr), expected_plat);

            let rand_ptr = lookup(AT_RANDOM).expect("AT_RANDOM");
            let rand_off = (rand_ptr - stack.sp) as usize;
            assert_eq!(&stack.bytes[rand_off..rand_off + 16], &random);

            let execfn_ptr = lookup(AT_EXECFN).expect("AT_EXECFN");
            assert_eq!(
                read_cstr(&stack.bytes, stack.sp, execfn_ptr),
                b"/usr/bin/spinloop"
            );
        }
    }

    // Reject interior NUL bytes and duplicate auxv keys.
    let bad_nul = InitialStackSpec {
        stack_top: X86_64_LAYOUT.default_stack_top,
        argv: &[b"bad\0arg"],
        envp: &[],
        execfn: None,
        random,
        auxv: &[],
    };
    assert_eq!(
        build_initial_stack::<X86_64>(&bad_nul),
        Err(StackError::InteriorNul)
    );

    let dup_auxv = InitialStackSpec {
        stack_top: X86_64_LAYOUT.default_stack_top,
        argv: &[],
        envp: &[],
        execfn: None,
        random,
        auxv: &[
            AuxvEntry::new(AT_ENTRY, 0x40_1000),
            AuxvEntry::new(AT_ENTRY, 0x40_2000),
        ],
    };
    assert_eq!(
        build_initial_stack::<X86_64>(&dup_auxv),
        Err(StackError::DuplicateAuxvKey(AT_ENTRY))
    );

    // ActiveArch matches target architecture.
    #[cfg(target_arch = "x86_64")]
    {
        assert_eq!(ActiveArch::KIND, ArchKind::X86_64);
        assert_eq!(rvisor_kernel_arch::syscall::SYS_RT_SIGACTION, 13);
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        assert_eq!(ActiveArch::KIND, ArchKind::Arm64);
        assert_eq!(rvisor_kernel_arch::syscall::SYS_RT_SIGACTION, 134);
    }
}
