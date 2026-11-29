#![forbid(unsafe_code)]

//! Acceptance tests for Package A1 (`rvisor-kernel-arch`, arm64).

use rvisor_kernel_abi::elf::{
    AT_ENTRY, AT_EXECFN, AT_NULL, AT_PAGESZ, AT_PHDR, AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM,
    ELF_MAGIC, ELFCLASS64, ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, EV_CURRENT, PF_R,
    PF_X, PT_LOAD,
};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_SIGINFO, SEGV_MAPERR, SIGSEGV, SIGTERM, SIGUSR1, SigInfo, SigSet,
    SignalStack,
};
use rvisor_kernel_arch::arm64::signal::{
    END_MARKER_OFFSET, FPSIMD_CONTEXT_SIZE, FPSIMD_FPCR_OFFSET, FPSIMD_FPSR_OFFSET, FPSIMD_MAGIC,
    FPSIMD_VREGS_OFFSET, RT_SIGFRAME_SIZE, RT_SIGFRAME_UC_OFFSET, SC_PSTATE_OFFSET,
    SC_RESERVED_OFFSET, UC_MCONTEXT_OFFSET,
};
use rvisor_kernel_arch::arm64::{
    ARM64_LAYOUT, Arm64, FpState, PAGE_SIZE, Regs, SIGRETURN_TRAMPOLINE_BYTES,
    SIGRETURN_TRAMPOLINE_OFFSET, build_rt_sigframe, parse_rt_sigframe, parse_rt_sigframe_at,
    pstate, restore_rt_sigframe, sanitize_user_pstate, sigreturn_trampoline_page, syscall,
    validate_user_pstate,
};
use rvisor_kernel_arch::stack::{
    AuxvEntry, EI_CLASS, EI_DATA, EI_VERSION, ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr,
    Elf64Phdr, ElfError, InitialStackSpec, build_initial_stack, parse_elf64,
};
use rvisor_kernel_arch::{Arch, SignalFrameError};

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(buf[off..off + 4].try_into().unwrap())
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(buf[off..off + 8].try_into().unwrap())
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[test]
fn a1_signal_frame_roundtrip_general_and_fp_state() {
    let mut interrupted = Regs::default();
    for (i, reg) in interrupted.general.pt.x.iter_mut().enumerate() {
        *reg = 0x0123_4567_89ab_c000u64.wrapping_add((i as u64 + 1) * 0x10_0001);
    }
    // Use an unaligned SP (+8) to confirm frame placement aligns down to 16 bytes.
    interrupted.general.pt.sp = ARM64_LAYOUT.default_stack_top - 8;
    interrupted.general.pt.pc = 0x0000_0000_0040_2240;
    // Live ARMv8.6-A EL0t user pstate (NZCV + SSBS bit 12).
    interrupted.general.pt.pstate = 0x6000_1000;
    interrupted.general.tpidr_el0 = 0x0000_7efe_1234_5670;
    for (i, vreg) in interrupted.fp.vregs.iter_mut().enumerate() {
        *vreg = [
            0x1111_0000_0000_0000 | ((i as u64) << 16) | 0x0001,
            0x2222_0000_0000_0000 | ((i as u64) << 16) | 0x0002,
        ];
    }
    interrupted.fp.fpsr = 0x0800_0017;
    interrupted.fp.fpcr = 0x0340_0000;

    let siginfo = SigInfo::fault(SIGSEGV, SEGV_MAPERR, 0x0000_0000_dead_beef);
    let action = KernelSigAction {
        handler: 0x0000_0000_0040_8000,
        flags: SA_SIGINFO,
        restorer: 0,
        mask: SigSet::of(SIGUSR1),
    };
    let old_mask = SigSet::of(SIGUSR1).union(SigSet::of(SIGTERM));
    let altstack = SignalStack {
        sp: 0x0000_7efe_2000_0000,
        flags: 0,
        _pad: 0,
        size: 0x1_0000,
    };

    let built = build_rt_sigframe(&interrupted, &siginfo, &action, old_mask, altstack)
        .expect("arm64 rt_sigframe build must succeed");

    // Exact Linux 6.12 arm64 frame size and 16-byte alignments.
    assert_eq!(built.bytes.len(), RT_SIGFRAME_SIZE);
    assert_eq!(built.layout.frame_size, 4688);
    assert_eq!(built.layout.frame_addr % 16, 0);
    assert_eq!(built.layout.info_addr, built.layout.frame_addr);
    assert_eq!(built.layout.ucontext_addr, built.layout.frame_addr + 128);
    assert_eq!(built.layout.ucontext_addr % 16, 0);
    assert_eq!(
        (built.layout.ucontext_addr + UC_MCONTEXT_OFFSET as u64) % 16,
        0
    );
    assert_eq!(
        (built.layout.ucontext_addr + UC_MCONTEXT_OFFSET as u64 + SC_RESERVED_OFFSET as u64) % 16,
        0
    );

    // Handler entry registers: x0=signo, x1=info, x2=ucontext, x30=trampoline, clean EL0t + FP.
    assert_eq!(built.handler_regs.general.pt.x[0], SIGSEGV as u64);
    assert_eq!(built.handler_regs.general.pt.x[1], built.layout.info_addr);
    assert_eq!(
        built.handler_regs.general.pt.x[2],
        built.layout.ucontext_addr
    );
    assert_eq!(
        built.handler_regs.general.pt.x[30],
        ARM64_LAYOUT.sigreturn_trampoline_addr
    );
    assert_eq!(built.handler_regs.general.pt.sp, built.layout.frame_addr);
    assert_eq!(built.handler_regs.general.pt.pc, action.handler);
    assert_eq!(built.handler_regs.general.pt.pstate, pstate::MODE_EL0T);
    assert_eq!(
        built.handler_regs.general.tpidr_el0,
        interrupted.general.tpidr_el0
    );
    assert_eq!(built.handler_regs.fp, FpState::default());

    // Verify fpsimd_context magic (0x46508001), size (528), field order, and (0, 0) end marker.
    let res = RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_RESERVED_OFFSET;
    assert_eq!(read_u32_le(&built.bytes, res), FPSIMD_MAGIC);
    assert_eq!(
        read_u32_le(&built.bytes, res + 4),
        FPSIMD_CONTEXT_SIZE as u32
    );
    assert_eq!(
        read_u32_le(&built.bytes, res + FPSIMD_FPSR_OFFSET),
        interrupted.fp.fpsr
    );
    assert_eq!(
        read_u32_le(&built.bytes, res + FPSIMD_FPCR_OFFSET),
        interrupted.fp.fpcr
    );
    for (i, vreg) in interrupted.fp.vregs.iter().enumerate() {
        assert_eq!(
            read_u64_le(&built.bytes, res + FPSIMD_VREGS_OFFSET + i * 16),
            vreg[0]
        );
        assert_eq!(
            read_u64_le(&built.bytes, res + FPSIMD_VREGS_OFFSET + i * 16 + 8),
            vreg[1]
        );
    }
    assert_eq!(read_u32_le(&built.bytes, res + END_MARKER_OFFSET), 0);
    assert_eq!(read_u32_le(&built.bytes, res + END_MARKER_OFFSET + 4), 0);

    // Parse back and verify exact restoration of all general regs, tpidr_el0, mask, altstack, FpState.
    let restored = parse_rt_sigframe_at(
        built.layout.frame_addr,
        &built.bytes,
        interrupted.general.tpidr_el0,
    )
    .expect("arm64 rt_sigframe parse must succeed");
    assert_eq!(restored.regs.general.pt, interrupted.general.pt);
    assert_eq!(
        restored.regs.general.tpidr_el0,
        interrupted.general.tpidr_el0
    );
    assert_eq!(restored.regs.fp, interrupted.fp);
    assert_eq!(restored.sigmask, old_mask);
    assert_eq!(restored.altstack, altstack);

    let restored_via_regs =
        restore_rt_sigframe(&built.bytes, &built.handler_regs).expect("restore_rt_sigframe");
    assert_eq!(restored_via_regs, restored);
}

#[test]
fn a1_signal_frame_rejects_or_sanitizes_privileged_pstate() {
    let mut interrupted = Regs::default();
    interrupted.general.pt.sp = ARM64_LAYOUT.default_stack_top;
    interrupted.general.pt.pc = 0x40_1000;
    interrupted.general.pt.pstate = 0x6000_1000;
    interrupted.general.tpidr_el0 = 0x7efe_0000_1000;

    let siginfo = SigInfo::fault(SIGUSR1, 0, 0);
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let built = build_rt_sigframe(
        &interrupted,
        &siginfo,
        &action,
        SigSet::EMPTY,
        SignalStack::default(),
    )
    .expect("baseline frame must build");

    let pstate_off = RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_PSTATE_OFFSET;

    // Tamper with EL1 mode bits, AArch32 mode bit, DAIF bits, and RES0 bits individually & together.
    let tampered_values = [
        0x6000_0000 | 0x0000_0004,        // EL1t mode
        0x6000_0000 | 0x0000_0005,        // EL1h mode
        0x6000_0000 | pstate::MODE32_BIT, // AArch32 bit
        0x6000_0000 | pstate::F_BIT,      // FIQ mask
        0x6000_0000 | pstate::I_BIT,      // IRQ mask
        0x6000_0000 | pstate::A_BIT,      // SError mask
        0x6000_0000 | pstate::D_BIT,      // Debug mask
        0x6000_0000 | pstate::DAIF_MASK,  // All DAIF bits
        0x6000_0000 | pstate::SS_BIT,     // Software Step (bit 21)
        0x6000_0000 | (1u64 << 22),       // RES0 (PAN)
        0x6000_0000 | (1u64 << 32),       // RES0 upper bit
        0xA000_1000 | 0x5 | pstate::MODE32_BIT | pstate::DAIF_MASK | pstate::RES0_MASK,
    ];

    for tampered_pstate in tampered_values {
        let mut frame = built.bytes.clone();
        write_u64_le(&mut frame, pstate_off, tampered_pstate);
        assert_eq!(
            parse_rt_sigframe(&frame, interrupted.general.tpidr_el0),
            Err(SignalFrameError::InvalidProcessorState(tampered_pstate)),
            "forged pstate {tampered_pstate:#018x} must be rejected"
        );

        let sanitized = sanitize_user_pstate(tampered_pstate);
        assert_eq!(sanitized, tampered_pstate & pstate::NZCV_MASK);
        assert_eq!(sanitized & pstate::FORBIDDEN_MASK, 0);
        assert_eq!(validate_user_pstate(sanitized), Ok(sanitized));
    }

    // Real EL0t hardware pstate with SSBS bit 12 remains valid.
    assert_eq!(validate_user_pstate(0x6000_1000), Ok(0x6000_1000));
    let restored = parse_rt_sigframe(&built.bytes, interrupted.general.tpidr_el0)
        .expect("real EL0t hardware pstate must parse");
    assert_eq!(restored.regs.general.pt.pstate, 0x6000_1000);
}

#[test]
fn a1_trampoline_bytes_encode_arm64_rt_sigreturn() {
    assert_eq!(Arm64::SIGRETURN_TRAMPOLINE, &SIGRETURN_TRAMPOLINE_BYTES);
    assert_eq!(SIGRETURN_TRAMPOLINE_BYTES.len(), 8);

    let insn0 = u32::from_le_bytes(SIGRETURN_TRAMPOLINE_BYTES[0..4].try_into().unwrap());
    let insn1 = u32::from_le_bytes(SIGRETURN_TRAMPOLINE_BYTES[4..8].try_into().unwrap());
    assert_eq!(insn0, 0xd280_1168, "mov x8, #139");
    assert_eq!(insn1, 0xd400_0001, "svc #0");

    // Fits inside ARM64_LAYOUT.sigreturn_trampoline_page at sigreturn_trampoline_addr.
    assert!(
        ARM64_LAYOUT
            .vdso_reserved
            .contains_range(ARM64_LAYOUT.sigreturn_trampoline_page, PAGE_SIZE)
    );
    assert_eq!(
        ARM64_LAYOUT.sigreturn_trampoline_page + SIGRETURN_TRAMPOLINE_OFFSET as u64,
        ARM64_LAYOUT.sigreturn_trampoline_addr
    );
    assert!(SIGRETURN_TRAMPOLINE_OFFSET + SIGRETURN_TRAMPOLINE_BYTES.len() <= PAGE_SIZE as usize);

    let page = sigreturn_trampoline_page();
    assert_eq!(page.len(), PAGE_SIZE as usize);
    assert_eq!(
        &page[SIGRETURN_TRAMPOLINE_OFFSET..SIGRETURN_TRAMPOLINE_OFFSET + 8],
        &SIGRETURN_TRAMPOLINE_BYTES
    );
}

#[test]
fn a1_elf_and_auxv_initial_stack_layout() {
    // Build a valid arm64 ELF64 header + single PT_LOAD program header and verify parsing.
    let mut e_ident = [0u8; 16];
    e_ident[0..4].copy_from_slice(&ELF_MAGIC);
    e_ident[EI_CLASS] = ELFCLASS64;
    e_ident[EI_DATA] = ELFDATA2LSB;
    e_ident[EI_VERSION] = EV_CURRENT;

    let ehdr = Elf64Ehdr {
        e_ident,
        e_type: ET_EXEC,
        e_machine: EM_AARCH64,
        e_version: u32::from(EV_CURRENT),
        e_entry: 0x0000_0000_0040_1000,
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
        p_vaddr: 0x0000_0000_0040_0000,
        p_paddr: 0x0000_0000_0040_0000,
        p_filesz: 256,
        p_memsz: 256,
        p_align: PAGE_SIZE,
    };

    let mut image = Vec::new();
    image.extend_from_slice(&ehdr.to_bytes());
    image.extend_from_slice(&phdr.to_bytes());
    image.resize(256, 0);

    let parsed = parse_elf64::<Arm64>(&image).expect("valid arm64 ELF64 must parse");
    assert_eq!(parsed.ehdr.e_machine, EM_AARCH64);
    assert_eq!(parsed.ehdr.e_ident[EI_CLASS], ELFCLASS64);
    assert_eq!(parsed.ehdr.e_ident[EI_DATA], ELFDATA2LSB);
    assert_eq!(parsed.phdrs.len(), 1);
    let phdr_vaddr = parsed.phdr_vaddr(0).expect("phdr vaddr inside PT_LOAD");
    assert_eq!(phdr_vaddr, 0x0000_0000_0040_0040);

    // ET_DYN (PIE) also accepted; wrong machine rejected.
    let mut pie_ehdr = ehdr;
    pie_ehdr.e_type = ET_DYN;
    assert_eq!(pie_ehdr.validate_for::<Arm64>(), Ok(()));

    let mut x86_ehdr = ehdr;
    x86_ehdr.e_machine = EM_X86_64;
    assert_eq!(
        x86_ehdr.validate_for::<Arm64>(),
        Err(ElfError::MachineMismatch {
            expected: EM_AARCH64,
            actual: EM_X86_64,
        })
    );

    // Construct initial guest stack image with argc, argv, envp, 16 AT_RANDOM bytes, and auxv.
    let random = [
        0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87, 0x98, 0xa9, 0xba, 0xcb, 0xdc, 0xed, 0xfe,
        0x0f,
    ];
    let argv: [&[u8]; 3] = [b"/bin/spinloop", b"--count", b"42"];
    let envp: [&[u8]; 2] = [b"PATH=/usr/bin:/bin", b"LANG=C"];
    let auxv_in = [
        AuxvEntry::new(AT_PHDR, phdr_vaddr),
        AuxvEntry::new(AT_PHENT, ELF64_PHDR_SIZE as u64),
        AuxvEntry::new(AT_PHNUM, 1),
        AuxvEntry::new(AT_PAGESZ, PAGE_SIZE),
        AuxvEntry::new(AT_ENTRY, parsed.ehdr.e_entry),
    ];

    let stack = build_initial_stack::<Arm64>(&InitialStackSpec {
        stack_top: ARM64_LAYOUT.default_stack_top,
        argv: &argv,
        envp: &envp,
        execfn: Some(b"/bin/spinloop"),
        random,
        auxv: &auxv_in,
    })
    .expect("initial guest stack must build");

    assert_eq!(stack.sp % 16, 0, "guest SP must be 16-byte aligned");
    assert_eq!(stack.sp + stack.bytes.len() as u64, stack.stack_top);

    // Walk raw stack memory starting at SP and verify every pointer and payload.
    let mut cursor = stack.sp;
    assert_eq!(stack.read_u64(cursor), Some(argv.len() as u64));
    cursor += 8;

    for (i, expected) in argv.iter().enumerate() {
        let ptr = stack.read_u64(cursor).expect("argv pointer");
        assert_eq!(ptr, stack.argv_addrs[i]);
        assert_eq!(stack.read_cstr(ptr), Some(*expected));
        cursor += 8;
    }
    assert_eq!(stack.read_u64(cursor), Some(0));
    cursor += 8;

    for (i, expected) in envp.iter().enumerate() {
        let ptr = stack.read_u64(cursor).expect("envp pointer");
        assert_eq!(ptr, stack.envp_addrs[i]);
        assert_eq!(stack.read_cstr(ptr), Some(*expected));
        cursor += 8;
    }
    assert_eq!(stack.read_u64(cursor), Some(0));
    cursor += 8;

    assert_eq!(cursor, stack.auxv_addr);
    let mut seen = Vec::new();
    loop {
        let key = stack.read_u64(cursor).expect("auxv key");
        let val = stack.read_u64(cursor + 8).expect("auxv val");
        cursor += 16;
        if key == AT_NULL {
            assert_eq!(val, 0);
            break;
        }
        seen.push((key, val));
    }

    assert!(seen.contains(&(AT_PHDR, phdr_vaddr)));
    assert!(seen.contains(&(AT_PHENT, 56)));
    assert!(seen.contains(&(AT_PHNUM, 1)));
    assert!(seen.contains(&(AT_PAGESZ, 4096)));
    assert!(seen.contains(&(AT_ENTRY, parsed.ehdr.e_entry)));
    assert!(seen.contains(&(AT_RANDOM, stack.random_addr)));
    assert!(seen.contains(&(AT_PLATFORM, stack.platform_addr)));
    let execfn_addr = stack.execfn_addr.expect("AT_EXECFN addr");
    assert!(seen.contains(&(AT_EXECFN, execfn_addr)));

    assert_eq!(stack.slice(stack.random_addr, 16), Some(random.as_slice()));
    assert_eq!(
        stack.read_cstr(stack.platform_addr),
        Some(b"aarch64".as_slice())
    );
    assert_eq!(
        stack.read_cstr(execfn_addr),
        Some(b"/bin/spinloop".as_slice())
    );
}

#[test]
fn a1_syscall_table_matches_arm64_without_x86_legacy_numbers() {
    // Verify uapi/asm-generic/unistd.h arm64 syscall numbers.
    assert_eq!(syscall::SYS_DUP3, 24);
    assert_eq!(syscall::SYS_OPENAT, 56);
    assert_eq!(syscall::SYS_PIPE2, 59);
    assert_eq!(syscall::SYS_WRITE, 64);
    assert_eq!(syscall::SYS_EXIT, 93);
    assert_eq!(syscall::SYS_EXIT_GROUP, 94);
    assert_eq!(syscall::SYS_SET_TID_ADDRESS, 96);
    assert_eq!(syscall::SYS_NANOSLEEP, 101);
    assert_eq!(syscall::SYS_CLOCK_GETTIME, 113);
    assert_eq!(syscall::SYS_RESTART_SYSCALL, 128);
    assert_eq!(syscall::SYS_RT_SIGACTION, 134);
    assert_eq!(syscall::SYS_RT_SIGPROCMASK, 135);
    assert_eq!(syscall::SYS_RT_SIGRETURN, 139);
    assert_eq!(syscall::SYS_GETPID, 172);
    assert_eq!(syscall::SYS_BRK, 214);
    assert_eq!(syscall::SYS_MUNMAP, 215);
    assert_eq!(syscall::SYS_CLONE, 220);
    assert_eq!(syscall::SYS_EXECVE, 221);
    assert_eq!(syscall::SYS_MMAP, 222);
    assert_eq!(syscall::SYS_MPROTECT, 226);

    // Top-level re-export matches active arm64 syscall module.
    assert_eq!(
        rvisor_kernel_arch::syscall::SYS_RT_SIGRETURN,
        syscall::SYS_RT_SIGRETURN
    );

    // Verify Arch trait constants and register/restart helpers.
    assert_eq!(Arm64::PLATFORM_NAME, "aarch64");
    assert_eq!(Arm64::SYSCALL_INSN_LEN, 4);
    assert_eq!(Arm64::RED_ZONE_SIZE, 0);

    let mut regs = Arm64::init_user_regs(0x0040_1004, ARM64_LAYOUT.default_stack_top);
    assert_eq!(Arm64::ip(&regs), 0x0040_1004);
    assert_eq!(Arm64::sp(&regs), ARM64_LAYOUT.default_stack_top);
    assert_eq!(regs.general.pt.pstate, pstate::MODE_EL0T);

    regs.general.pt.x[8] = syscall::SYS_NANOSLEEP;
    regs.general.pt.x[0] = 0x1111;
    regs.general.pt.x[1] = 0x2222;
    regs.general.pt.x[2] = 0x3333;
    regs.general.pt.x[3] = 0x4444;
    regs.general.pt.x[4] = 0x5555;
    regs.general.pt.x[5] = 0x6666;
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_NANOSLEEP);
    assert_eq!(
        Arm64::syscall_args(&regs),
        [0x1111, 0x2222, 0x3333, 0x4444, 0x5555, 0x6666]
    );

    // Snapshot orig_x0, overwrite x0 with an error return, then restart: pc rewinds by 4 and x0 restores.
    Arm64::save_syscall_restart_state(&mut regs);
    assert_eq!(regs.general.orig_x0, 0x1111);
    Arm64::set_syscall_ret(&mut regs, (-512i64) as u64);
    assert_eq!(Arm64::syscall_ret(&regs), (-512i64) as u64);

    Arm64::prepare_syscall_restart(&mut regs);
    assert_eq!(Arm64::ip(&regs), 0x0040_1000);
    assert_eq!(regs.general.pt.x[0], 0x1111);
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_NANOSLEEP);

    // Restart-block rewinds pc by 4, restores x0 from orig_x0, and sets x8 = SYS_RESTART_SYSCALL.
    Arm64::set_ip(&mut regs, 0x0040_2004);
    Arm64::set_syscall_ret(&mut regs, (-516i64) as u64);
    Arm64::prepare_restart_syscall_block(&mut regs);
    assert_eq!(Arm64::ip(&regs), 0x0040_2000);
    assert_eq!(regs.general.pt.x[0], 0x1111);
    assert_eq!(Arm64::syscall_nr(&regs), syscall::SYS_RESTART_SYSCALL);

    // FP state accessors via Arch trait.
    Arm64::fp_state_mut(&mut regs).fpsr = 0x0000_001f;
    assert_eq!(Arm64::fp_state(&regs).fpsr, 0x0000_001f);
}
