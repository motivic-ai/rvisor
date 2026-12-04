use super::*;
use rvisor_kernel_abi::signal::{BUS_ADRERR, SA_SIGINFO, SEGV_MAPERR, SIGALRM, SIGTERM, SIGUSR1};

fn sample_interrupted_state() -> (Regs, FpState) {
    let mut regs = Regs::default();
    for (i, reg) in regs.pt.x.iter_mut().enumerate() {
        *reg = 0x1000_0000_0000_0000 + (i as u64) * 0x0101_0101_0001;
    }
    // Intentionally unaligned SP (+8) to verify frame_addr aligns down to 16 bytes.
    regs.pt.sp = ARM64_LAYOUT.default_stack_top - 8;
    regs.pt.pc = 0x0000_0000_0040_1234;
    // Real ARMv8.6-A EL0t pstate: NZCV Z|C + SSBS bit 12.
    regs.pt.pstate = 0x6000_1000;
    regs.tpidr_el0 = 0x0000_7efe_0012_3450;
    regs.orig_x0 = 0xdead_beef;
    let mut fp = FpState::default();
    for (i, vreg) in fp.vregs.iter_mut().enumerate() {
        *vreg = [
            0xa000_0000_0000_0000 | ((i as u64) << 8) | 0x01,
            0xb000_0000_0000_0000 | ((i as u64) << 8) | 0x02,
        ];
    }
    fp.fpsr = 0x0800_0015;
    fp.fpcr = 0x0340_0000;
    (regs, fp)
}

fn reserved_offset_in_frame() -> usize {
    RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_RESERVED_OFFSET
}

fn pstate_offset_in_frame() -> usize {
    RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_PSTATE_OFFSET
}

#[test]
fn roundtrip_with_real_hardware_pstate_and_restorer_vs_trampoline() {
    let (interrupted, interrupted_fp) = sample_interrupted_state();
    let old_mask = SigSet::of(SIGUSR1).union(SigSet::of(SIGTERM));
    let altstack = SignalStack {
        sp: 0x0000_7efe_1000_0000,
        flags: 0,
        _pad: 0,
        size: 0x1_0000,
    };
    let siginfo = SigInfo::fault(SIGSEGV, SEGV_MAPERR, 0x0000_0000_dead_0000);

    // 1. Without SA_RESTORER -> x30 must point to fixed Rule H2 trampoline address.
    let action_tramp = KernelSigAction {
        handler: 0x0000_0000_0040_9000,
        flags: SA_SIGINFO,
        restorer: 0x0000_0000_0040_ffff, // ignored when SA_RESTORER is unset
        mask: SigSet::EMPTY,
    };
    let built = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action_tramp,
        old_mask,
        altstack,
    )
    .expect("build must succeed");

    assert_eq!(built.bytes.len(), RT_SIGFRAME_SIZE);
    assert_eq!(built.layout.frame_size, RT_SIGFRAME_SIZE);
    assert_eq!(built.layout.frame_addr % 16, 0);
    assert_eq!(built.layout.info_addr, built.layout.frame_addr);
    assert_eq!(built.layout.ucontext_addr, built.layout.frame_addr + 128);
    assert_eq!(
        built.layout.restorer_addr,
        ARM64_LAYOUT.sigreturn_trampoline_addr
    );
    assert!(!built.layout.on_altstack);

    assert_eq!(built.handler_regs.pt.x[0], SIGSEGV as u64);
    assert_eq!(built.handler_regs.pt.x[1], built.layout.info_addr);
    assert_eq!(built.handler_regs.pt.x[2], built.layout.ucontext_addr);
    assert_eq!(
        built.handler_regs.pt.x[30],
        ARM64_LAYOUT.sigreturn_trampoline_addr
    );
    assert_eq!(built.handler_regs.pt.sp, built.layout.frame_addr);
    assert_eq!(built.handler_regs.pt.pc, action_tramp.handler);
    assert_eq!(built.handler_regs.pt.pstate, pstate::MODE_EL0T);
    assert_eq!(built.handler_regs.tpidr_el0, interrupted.tpidr_el0);

    assert_eq!(read_siginfo(&built.bytes), Ok(siginfo));
    assert_eq!(read_fault_address(&built.bytes), Ok(0x0000_0000_dead_0000));

    // Verify fpsimd_context field ordering (head, fpsr, fpcr, vregs) vs FpState.
    let res = reserved_offset_in_frame();
    assert_eq!(read_u32_le(&built.bytes, res), FPSIMD_MAGIC);
    assert_eq!(read_u32_le(&built.bytes, res + 4), 528);
    assert_eq!(read_u32_le(&built.bytes, res + 8), interrupted_fp.fpsr);
    assert_eq!(read_u32_le(&built.bytes, res + 12), interrupted_fp.fpcr);
    assert_eq!(
        read_u64_le(&built.bytes, res + 16),
        interrupted_fp.vregs[0][0]
    );
    assert_eq!(
        read_u64_le(&built.bytes, res + 24),
        interrupted_fp.vregs[0][1]
    );
    assert_eq!(read_u32_le(&built.bytes, res + 528), 0);
    assert_eq!(read_u32_le(&built.bytes, res + 532), 0);

    // Restore via restore_rt_sigframe while handler changed tpidr_el0 to test preservation.
    let mut handler_now = built.handler_regs;
    handler_now.tpidr_el0 = 0x0000_7efe_9999_8880;
    let restored = restore_rt_sigframe(&built.bytes, &handler_now).expect("restore must pass");
    assert_eq!(restored.regs.pt, interrupted.pt);
    assert_eq!(restored.regs.tpidr_el0, 0x0000_7efe_9999_8880);
    assert_eq!(restored.regs.orig_x0, 0);
    assert_eq!(restored.fp, interrupted_fp);
    assert_eq!(restored.sigmask, old_mask);
    assert_eq!(restored.altstack, altstack);

    // 2. With SA_RESTORER -> x30 must use action.restorer.
    let action_restorer = KernelSigAction {
        handler: 0x0000_0000_0040_9000,
        flags: SA_SIGINFO | SA_RESTORER,
        restorer: 0x0000_0000_0040_8888,
        mask: SigSet::EMPTY,
    };
    let built_r = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action_restorer,
        old_mask,
        altstack,
    )
    .expect("build with SA_RESTORER must succeed");
    assert_eq!(built_r.layout.restorer_addr, 0x0000_0000_0040_8888);
    assert_eq!(built_r.handler_regs.pt.x[30], 0x0000_0000_0040_8888);
}

#[test]
fn fault_address_set_only_for_sigsegv_and_sigbus() {
    let (interrupted, interrupted_fp) = sample_interrupted_state();
    let action = KernelSigAction {
        handler: 0x40_1000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let alt = SignalStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };

    let bus_info = SigInfo::fault(SIGBUS, BUS_ADRERR, 0x1234_5678);
    let built_bus = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &bus_info,
        &action,
        SigSet::EMPTY,
        alt,
    )
    .expect("SIGBUS build");
    assert_eq!(read_fault_address(&built_bus.bytes), Ok(0x1234_5678));

    let alrm_info = SigInfo::fault(SIGALRM, 0, 0x9999_9999);
    let built_alrm = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &alrm_info,
        &action,
        SigSet::EMPTY,
        alt,
    )
    .expect("SIGALRM build");
    assert_eq!(read_fault_address(&built_alrm.bytes), Ok(0));
}

#[test]
fn altstack_selection_nested_and_overflow_checks() {
    let (mut interrupted, interrupted_fp) = sample_interrupted_state();
    let siginfo = SigInfo::fault(SIGUSR1, 0, 0);
    let action = KernelSigAction {
        handler: 0x40_2000,
        flags: SA_ONSTACK,
        restorer: 0,
        mask: SigSet::EMPTY,
    };

    // Exact fit on 16-byte-aligned altstack.
    let exact_alt = SignalStack {
        sp: 0x2000_0000,
        flags: 0,
        _pad: 0,
        size: RT_SIGFRAME_SIZE as u64,
    };
    let built = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action,
        SigSet::EMPTY,
        exact_alt,
    )
    .expect("exact-size aligned altstack must fit");
    assert!(built.layout.on_altstack);
    assert_eq!(built.layout.frame_addr, 0x2000_0000);

    // At sp == ss_sp the task is not on the altstack (Linux `on_sig_stack()`), so a
    // nested SA_ONSTACK signal starts again from the top, as Linux does.
    assert_eq!(built.handler_regs.pt.sp, exact_alt.sp);
    let nested = build_rt_sigframe(
        &built.handler_regs,
        &FpState::default(),
        &siginfo,
        &action,
        SigSet::EMPTY,
        exact_alt,
    )
    .expect("sp == ss_sp is off the altstack");
    assert_eq!(nested.layout.frame_addr, 0x2000_0000);

    // One byte above ss_sp is on the altstack, and a nested frame cannot fit.
    let mut just_above = built.handler_regs;
    just_above.pt.sp = exact_alt.sp + 16;
    assert_eq!(
        build_rt_sigframe(
            &just_above,
            &FpState::default(),
            &siginfo,
            &action,
            SigSet::EMPTY,
            exact_alt
        ),
        Err(SignalFrameError::AltStackTooSmall)
    );

    // Nested signal on 2-frame altstack succeeds and grows down below first frame.
    let two_frame_alt = SignalStack {
        sp: 0x2000_0000,
        flags: 0,
        _pad: 0,
        size: (RT_SIGFRAME_SIZE * 2) as u64,
    };
    let first = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action,
        SigSet::EMPTY,
        two_frame_alt,
    )
    .expect("first frame on altstack");
    assert_eq!(
        first.layout.frame_addr,
        0x2000_0000 + RT_SIGFRAME_SIZE as u64
    );
    let second = build_rt_sigframe(
        &first.handler_regs,
        &FpState::default(),
        &siginfo,
        &action,
        SigSet::EMPTY,
        two_frame_alt,
    )
    .expect("second nested frame on altstack");
    assert!(second.layout.on_altstack);
    assert_eq!(second.layout.frame_addr, 0x2000_0000);

    // Too-small altstack (1 byte short).
    let small_alt = SignalStack {
        sp: 0x2000_0000,
        flags: 0,
        _pad: 0,
        size: (RT_SIGFRAME_SIZE - 1) as u64,
    };
    assert_eq!(
        build_rt_sigframe(
            &interrupted,
            &interrupted_fp,
            &siginfo,
            &action,
            SigSet::EMPTY,
            small_alt
        ),
        Err(SignalFrameError::AltStackTooSmall)
    );

    // Unaligned altstack base with exact RT_SIGFRAME_SIZE fails after aligning frame down.
    let unaligned_alt = SignalStack {
        sp: 0x2000_0008,
        flags: 0,
        _pad: 0,
        size: RT_SIGFRAME_SIZE as u64,
    };
    assert_eq!(
        build_rt_sigframe(
            &interrupted,
            &interrupted_fp,
            &siginfo,
            &action,
            SigSet::EMPTY,
            unaligned_alt
        ),
        Err(SignalFrameError::AltStackTooSmall)
    );

    // Disabled altstack falls back to normal thread stack.
    let disabled_alt = SignalStack {
        sp: 0x2000_0000,
        flags: SS_DISABLE,
        _pad: 0,
        size: 100,
    };
    let fallback = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action,
        SigSet::EMPTY,
        disabled_alt,
    )
    .expect("SS_DISABLE falls back to normal stack");
    assert!(!fallback.layout.on_altstack);

    // Main stack overflow when SP < RT_SIGFRAME_SIZE.
    interrupted.pt.sp = 1024;
    assert_eq!(
        build_rt_sigframe(
            &interrupted,
            &interrupted_fp,
            &siginfo,
            &action,
            SigSet::EMPTY,
            disabled_alt
        ),
        Err(SignalFrameError::StackOverflow)
    );
}

#[test]
fn pstate_rejects_every_forbidden_bit_class_and_accepts_hardware_ssbs() {
    let (interrupted, interrupted_fp) = sample_interrupted_state();
    let siginfo = SigInfo::fault(SIGUSR1, 0, 0);
    let action = KernelSigAction {
        handler: 0x40_1000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let alt = SignalStack::default();
    let built = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action,
        SigSet::EMPTY,
        alt,
    )
    .expect("baseline frame");

    // Real hardware pstate values accepted.
    for valid in [
        pstate::MODE_EL0T,
        pstate::NZCV_MASK,
        0x6000_1000,
        pstate::SSBS_BIT,
    ] {
        assert_eq!(validate_user_pstate(valid), Ok(valid));
    }

    // Each forbidden bit class tested individually and combined.
    let forbidden_cases = [
        ("EL1t mode", 0x0000_0004u64),
        ("EL1h mode", 0x0000_0005u64),
        ("EL2h mode", 0x0000_0009u64),
        ("EL3h mode", 0x0000_000Du64),
        ("MODE32_BIT", pstate::MODE32_BIT),
        ("F_BIT", pstate::F_BIT),
        ("I_BIT", pstate::I_BIT),
        ("A_BIT", pstate::A_BIT),
        ("D_BIT", pstate::D_BIT),
        ("SS_BIT (Software Step bit 21)", pstate::SS_BIT),
        ("RES0 bit 5", 1u64 << 5),
        ("RES0 bit 13", 1u64 << 13),
        ("RES0 IL bit 20", 1u64 << 20),
        ("RES0 PAN bit 22", 1u64 << 22),
        ("RES0 UAO bit 23", 1u64 << 23),
        ("RES0 upper bit 32", 1u64 << 32),
        ("RES0 top bit 63", 1u64 << 63),
        (
            "combined privileged+DAIF+RES0",
            0x6000_1000 | 0x5 | pstate::MODE32_BIT | pstate::DAIF_MASK | pstate::RES0_MASK,
        ),
    ];

    for (label, bad_bits) in forbidden_cases {
        let tampered_pstate = 0x6000_0000 | bad_bits;
        let mut tampered = built.bytes.clone();
        write_u64_le(&mut tampered, pstate_offset_in_frame(), tampered_pstate);
        assert_eq!(
            parse_rt_sigframe(&tampered, interrupted.tpidr_el0),
            Err(SignalFrameError::InvalidProcessorState(tampered_pstate)),
            "must reject {label}"
        );

        let sanitized = sanitize_user_pstate(tampered_pstate);
        assert_eq!(
            sanitized, 0x6000_0000,
            "sanitize must keep only NZCV for {label}"
        );
        assert_eq!(validate_user_pstate(sanitized), Ok(0x6000_0000));
    }
}

#[test]
fn reserved_record_chain_validation_and_unknown_record_skipping() {
    let (interrupted, interrupted_fp) = sample_interrupted_state();
    let siginfo = SigInfo::fault(SIGUSR1, 0, 0);
    let action = KernelSigAction {
        handler: 0x40_1000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let built = build_rt_sigframe(
        &interrupted,
        &interrupted_fp,
        &siginfo,
        &action,
        SigSet::EMPTY,
        SignalStack::default(),
    )
    .expect("baseline frame");
    let res = reserved_offset_in_frame();

    // 1. Unknown valid 16-byte-aligned record before and after fpsimd_context is skipped cleanly.
    let mut with_unknown = built.bytes.clone();
    with_unknown[res..res + SC_RESERVED_SIZE].fill(0);
    // ESR_MAGIC (0x45535201), size 16 at offset 0.
    write_u32_le(&mut with_unknown, res, 0x4553_5201);
    write_u32_le(&mut with_unknown, res + 4, 16);
    write_u64_le(&mut with_unknown, res + 8, 0x9200_0004);
    // fpsimd_context at offset 16..544.
    write_fpsimd_context(&mut with_unknown[res + 16..res + 16 + 528], &interrupted_fp);
    // Another unknown record at offset 544..576 (size 32).
    write_u32_le(&mut with_unknown, res + 544, 0x1234_5678);
    write_u32_le(&mut with_unknown, res + 548, 32);
    // (0, 0) terminator at offset 576.
    write_u32_le(&mut with_unknown, res + 576, 0);
    write_u32_le(&mut with_unknown, res + 580, 0);
    let restored = parse_rt_sigframe(&with_unknown, 0).expect("unknown aligned records ok");
    assert_eq!(restored.fp, interrupted_fp);

    // 2. Duplicate FPSIMD_MAGIC rejected.
    let mut dup = built.bytes.clone();
    write_fpsimd_context(&mut dup[res + 528..res + 528 + 528], &interrupted_fp);
    write_u32_le(&mut dup, res + 1056, 0);
    write_u32_le(&mut dup, res + 1060, 0);
    assert_eq!(
        parse_rt_sigframe(&dup, 0),
        Err(SignalFrameError::DuplicateRecord {
            magic: FPSIMD_MAGIC
        })
    );

    // 3. Missing fpsimd_context (immediate (0, 0) terminator) rejected.
    let mut no_fp = built.bytes.clone();
    no_fp[res..res + SC_RESERVED_SIZE].fill(0);
    assert_eq!(
        parse_rt_sigframe(&no_fp, 0),
        Err(SignalFrameError::MissingFpState)
    );

    // 4. Missing (0, 0) terminator (records fill exact 4096 bytes) rejected.
    let mut no_term = built.bytes.clone();
    // Fill remaining 4096 - 528 = 3568 bytes (a multiple of 16) with an unknown record.
    write_u32_le(&mut no_term, res + 528, 0x1122_3344);
    write_u32_le(&mut no_term, res + 532, (SC_RESERVED_SIZE - 528) as u32);
    assert_eq!(
        parse_rt_sigframe(&no_term, 0),
        Err(SignalFrameError::MissingEndMarker)
    );

    // 5. Unaligned record size (not multiple of 16) rejected.
    let mut unaligned_sz = built.bytes.clone();
    write_u32_le(&mut unaligned_sz, res + 528, 0x1122_3344);
    write_u32_le(&mut unaligned_sz, res + 532, 24);
    assert_eq!(
        parse_rt_sigframe(&unaligned_sz, 0),
        Err(SignalFrameError::MalformedContextRecord { offset: 528 })
    );

    // 6. Wrong size for FPSIMD_MAGIC (e.g. 512 instead of 528) rejected.
    let mut bad_fp_sz = built.bytes.clone();
    write_u32_le(&mut bad_fp_sz, res + 4, 512);
    assert_eq!(
        parse_rt_sigframe(&bad_fp_sz, 0),
        Err(SignalFrameError::MalformedContextRecord { offset: 0 })
    );

    // 7. Record size exceeding __reserved buffer rejected.
    let mut oob = built.bytes.clone();
    write_u32_le(&mut oob, res + 528, 0x1122_3344);
    write_u32_le(&mut oob, res + 532, 4096);
    assert_eq!(
        parse_rt_sigframe(&oob, 0),
        Err(SignalFrameError::MalformedContextRecord { offset: 528 })
    );

    // 8. Non-zero size with zero magic rejected.
    let mut zero_magic = built.bytes.clone();
    write_u32_le(&mut zero_magic, res + 528, 0);
    write_u32_le(&mut zero_magic, res + 532, 16);
    assert_eq!(
        parse_rt_sigframe(&zero_magic, 0),
        Err(SignalFrameError::MalformedContextRecord { offset: 528 })
    );

    // 9. Truncated buffer and misaligned guest address rejected.
    assert_eq!(
        parse_rt_sigframe(&built.bytes[..RT_SIGFRAME_SIZE - 1], 0),
        Err(SignalFrameError::BufferTooSmall {
            expected: RT_SIGFRAME_SIZE,
            actual: RT_SIGFRAME_SIZE - 1,
        })
    );
    assert_eq!(
        parse_ucontext(&built.bytes[RT_SIGFRAME_UC_OFFSET..RT_SIGFRAME_SIZE - 1], 0),
        Err(SignalFrameError::BufferTooSmall {
            expected: UCONTEXT_SIZE,
            actual: UCONTEXT_SIZE - 1,
        })
    );
    assert_eq!(
        parse_rt_sigframe_at(built.layout.frame_addr + 8, &built.bytes, 0),
        Err(SignalFrameError::Misaligned {
            addr: built.layout.frame_addr + 8,
            align: 16,
        })
    );

    // 10. Non-zero magic with zero size, sub-16 size, and u32::MAX size rejected.
    for bad_size in [0u32, 8u32, u32::MAX] {
        let mut bad = built.bytes.clone();
        write_u32_le(&mut bad, res + 528, 0x1122_3344);
        write_u32_le(&mut bad, res + 532, bad_size);
        assert_eq!(
            parse_rt_sigframe(&bad, 0),
            Err(SignalFrameError::MalformedContextRecord { offset: 528 })
        );
    }
}

#[test]
fn build_into_zeroes_dirty_buffer_and_validates_signal_range() {
    let (interrupted, interrupted_fp) = sample_interrupted_state();
    let action = KernelSigAction {
        handler: 0x40_1000,
        flags: 0,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let alt = SignalStack::default();

    // Invalid signal numbers rejected; boundaries 1 and 64 accepted.
    for bad_sig in [-1, 0, 65] {
        let info = SigInfo::fault(bad_sig, 0, 0);
        assert_eq!(
            build_rt_sigframe(
                &interrupted,
                &interrupted_fp,
                &info,
                &action,
                SigSet::EMPTY,
                alt
            ),
            Err(SignalFrameError::InvalidSignal(bad_sig))
        );
    }
    for ok_sig in [1, 64] {
        let info = SigInfo::fault(ok_sig, 0, 0);
        assert!(
            build_rt_sigframe(
                &interrupted,
                &interrupted_fp,
                &info,
                &action,
                SigSet::EMPTY,
                alt
            )
            .is_ok()
        );
    }

    // Buffer too small rejected.
    let mut short = [0u8; RT_SIGFRAME_SIZE - 1];
    let info = SigInfo::fault(SIGUSR1, 0, 0);
    assert_eq!(
        build_rt_sigframe_into(
            &interrupted,
            &interrupted_fp,
            &info,
            &action,
            SigSet::EMPTY,
            alt,
            &mut short
        ),
        Err(SignalFrameError::BufferTooSmall {
            expected: RT_SIGFRAME_SIZE,
            actual: RT_SIGFRAME_SIZE - 1,
        })
    );

    // Pre-filled dirty buffer has all padding and unused __reserved bytes strictly zeroed.
    let mut dirty = [0xAAu8; RT_SIGFRAME_SIZE];
    let (_layout, _handler) = build_rt_sigframe_into(
        &interrupted,
        &interrupted_fp,
        &info,
        &action,
        SigSet::of(SIGUSR1),
        alt,
        &mut dirty,
    )
    .expect("build_into must succeed");
    // siginfo._pad (12..16)
    assert_eq!(&dirty[12..16], &[0u8; 4]);
    // ucontext uc_sigmask 120-byte glibc/musl pad + 8-byte align pad (128+48..128+176)
    assert!(
        dirty[RT_SIGFRAME_UC_OFFSET + 48..RT_SIGFRAME_UC_OFFSET + 176]
            .iter()
            .all(|&b| b == 0)
    );
    // sigcontext 8-byte align pad before __reserved (128+176+280..128+176+288)
    let sc_base = RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET;
    assert_eq!(&dirty[sc_base + 280..sc_base + 288], &[0u8; 8]);
    // unused __reserved tail after fpsimd_context (528..4096)
    let res = reserved_offset_in_frame();
    assert!(
        dirty[res + END_MARKER_OFFSET..res + SC_RESERVED_SIZE]
            .iter()
            .all(|&b| b == 0)
    );

    // Altstack sp + size u64 overflow rejected.
    let overflow_alt = SignalStack {
        sp: u64::MAX - 16,
        flags: 0,
        _pad: 0,
        size: 0x10000,
    };
    let onstack_action = KernelSigAction {
        flags: SA_ONSTACK,
        ..action
    };
    assert_eq!(
        build_rt_sigframe(
            &interrupted,
            &interrupted_fp,
            &info,
            &onstack_action,
            SigSet::EMPTY,
            overflow_alt
        ),
        Err(SignalFrameError::AltStackTooSmall)
    );

    // User-sent SIGSEGV/SIGBUS (si_code <= 0, e.g. SI_USER=0 or SI_TKILL=-6)
    // must NOT leak (si_pid, si_uid) from siginfo.fields[0..8] into fault_address.
    for code in [0i32, -6i32] {
        let user_segv = SigInfo::fault(SIGSEGV, code, 0x0000_03e8_0000_04d2);
        let built = build_rt_sigframe(
            &interrupted,
            &interrupted_fp,
            &user_segv,
            &action,
            SigSet::EMPTY,
            alt,
        )
        .expect("user-sent SIGSEGV builds cleanly");
        assert_eq!(
            read_fault_address(&built.bytes),
            Ok(0),
            "user-sent SIGSEGV with si_code={code} must zero fault_address"
        );
    }

    // Nested signal WITHOUT SA_ONSTACK while already executing on an enabled altstack
    // must still reject overflowing below altstack.sp.
    let active_alt = SignalStack {
        sp: 0x0000_7efe_3000_0000,
        flags: 0,
        _pad: 0,
        size: 0x4000,
    };
    let mut on_alt_regs = interrupted;
    on_alt_regs.pt.sp = active_alt.sp + 256; // not enough room for 4688B frame
    let no_onstack_action = KernelSigAction {
        flags: 0, // no SA_ONSTACK
        ..action
    };
    assert_eq!(
        build_rt_sigframe(
            &on_alt_regs,
            &interrupted_fp,
            &info,
            &no_onstack_action,
            SigSet::EMPTY,
            active_alt
        ),
        Err(SignalFrameError::AltStackTooSmall)
    );
}
