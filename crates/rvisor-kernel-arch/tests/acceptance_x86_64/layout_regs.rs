use core::mem::{align_of, offset_of, size_of};

use rvisor_kernel_abi::elf::EM_X86_64;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_arch::arm64::Arm64;
use rvisor_kernel_arch::x86_64::{
    CANONICAL_USER_MAX, CpuFeatures, FPSTATE_TOTAL_SIZE, FXSAVE_FP_LAYOUT, FpState, FpxSwBytes,
    Regs, SigContext, UContext, USER_CS, USER_DS, USER32_CS, USERTRAP_TABLE, UserRegs, X86_64,
    X86_64_LAYOUT, XFEATURE_MASK_FPSSE, XSTATE_HEADER_SIZE, XSTATE_MIN_SIZE, XstateHeader,
    arch_prctl, eflags, is_canonical_user_addr, regset, syscall, xsave_fp_layout,
};
use rvisor_kernel_arch::{Arch, ArchKind, FpStateLayout};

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
