use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_ONSTACK, SA_RESTORER, SA_SIGINFO, SEGV_MAPERR, SIGKILL, SIGSEGV, SIGSTOP,
    SIGTERM, SIGUSR1, SS_DISABLE, SigInfo, SigSet, SignalStack,
};
use rvisor_kernel_arch::x86_64::{
    FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2, FPSTATE_TOTAL_SIZE, FXSAVE_FP_LAYOUT,
    FXSAVE_REGS_SIZE, FpState, FpxSwBytes, UC_FP_XSTATE, UC_SIGCONTEXT_SS, UC_STRICT_RESTORE_SS,
    UContext, USER_CS, USER_DS, X86_64, X86_64_LAYOUT, XFEATURE_MASK_FPSSE, XSAVE_XSTATE_BV_OFFSET,
    XSTATE_MIN_SIZE, XstateHeader, build_rt_sigframe, build_rt_sigframe_xsave, eflags,
    parse_rt_sigframe, parse_rt_sigframe_split, rt_sigframe_max_size, sigframe_xstate_size,
    xsave_fp_layout, xsave_image_from_sigframe,
};
use rvisor_kernel_arch::{Arch, SignalFrameError};

use crate::read_u64_le;

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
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
