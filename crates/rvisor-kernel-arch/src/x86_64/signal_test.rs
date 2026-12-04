use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_SIGINFO, SEGV_MAPERR, SIGSEGV, SS_DISABLE, SigInfo, SigSet, SignalStack,
};

use crate::x86_64::{
    FpState, X86_64, X86_64_LAYOUT, XFEATURE_MASK_FPSSE, XSTATE_MIN_SIZE, build_rt_sigframe_xsave,
};
use crate::{Arch, SignalFrameError};

#[test]
fn build_rt_sigframe_xsave_rejects_short_xsave_buffers() {
    let regs = X86_64::init_user_regs(0x0000_5555_5555_1234, X86_64_LAYOUT.default_stack_top);
    let action = KernelSigAction {
        handler: 0x0000_5555_5555_4000,
        flags: SA_SIGINFO,
        restorer: 0,
        mask: SigSet::EMPTY,
    };
    let info = SigInfo::fault(SIGSEGV, SEGV_MAPERR, 0x0000_1234_5678_9000);
    let altstack = SignalStack {
        sp: 0,
        flags: SS_DISABLE,
        _pad: 0,
        size: 0,
    };

    for len in [0usize, 1, FpState::FXSAVE_SIZE, XSTATE_MIN_SIZE - 1] {
        let short = vec![0u8; len];
        let err = build_rt_sigframe_xsave(
            &regs,
            &short,
            XFEATURE_MASK_FPSSE,
            &action,
            &info,
            SigSet::EMPTY,
            altstack,
        )
        .expect_err("xsave buffers shorter than XSTATE_MIN_SIZE must be rejected");
        assert_eq!(err, SignalFrameError::InvalidFpState);
    }
}
