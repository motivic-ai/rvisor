use rvisor_kernel_abi::elf::{
    AT_BASE, AT_CLKTCK, AT_EGID, AT_ENTRY, AT_EUID, AT_EXECFN, AT_GID, AT_NULL, AT_PAGESZ, AT_PHDR,
    AT_PHENT, AT_PHNUM, AT_PLATFORM, AT_RANDOM, AT_SECURE, AT_UID, ELF_MAGIC, ELFCLASS64,
    ELFDATA2LSB, EM_AARCH64, EM_X86_64, ET_DYN, ET_EXEC, EV_CURRENT, PF_R, PF_X, PT_LOAD,
};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTORER, SIGUSR1, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64};
use rvisor_kernel_arch::stack::{
    AuxvEntry, ELF64_EHDR_SIZE, ELF64_PHDR_SIZE, Elf64Ehdr, Elf64Phdr, ElfError, InitialStackSpec,
    StackError, build_initial_stack, parse_elf64,
};
use rvisor_kernel_arch::x86_64::{
    FPSTATE_TOTAL_SIZE, FpState, X86_64, X86_64_LAYOUT, build_rt_sigframe,
};
use rvisor_kernel_arch::{ActiveArch, Arch, ArchKind, SignalFrameError};

use crate::read_u64_le;

fn read_cstr(buf: &[u8], base: u64, addr: u64) -> Vec<u8> {
    let start = (addr - base) as usize;
    let end = buf[start..]
        .iter()
        .position(|&b| b == 0)
        .expect("NUL-terminated string");
    buf[start..start + end].to_vec()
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
