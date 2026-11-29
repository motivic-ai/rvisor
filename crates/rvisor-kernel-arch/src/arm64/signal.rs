//! arm64 (`aarch64`) Linux `rt_sigframe` construction, parsing, and `PSTATE` validation.
//!
//! Layout matches the Linux 6.12 arm64 UAPI (`arch/arm64/kernel/signal.c`,
//! `include/uapi/asm-generic/ucontext.h`, `arch/arm64/include/uapi/asm/sigcontext.h`):
//!
//! ```text
//! rt_sigframe (4688 bytes, 16-byte aligned at sp):
//!   +0    siginfo_t  (128 bytes)
//!   +128  ucontext_t (4560 bytes, 16-byte aligned):
//!           +0    uc_flags    (u64)
//!           +8    uc_link     (u64)
//!           +16   uc_stack    (stack_t, 24 bytes: ss_sp, ss_flags, pad, ss_size)
//!           +40   uc_sigmask  (128 bytes: 8-byte kernel sigset + 120-byte glibc/musl pad)
//!           +168  _pad        (8 bytes, aligns uc_mcontext to 16)
//!           +176  uc_mcontext (struct sigcontext, 4384 bytes, 16-byte aligned):
//!                   +0    fault_address (u64)
//!                   +8    regs[31]      (248 bytes: x0..=x30)
//!                   +256  sp            (u64)
//!                   +264  pc            (u64)
//!                   +272  pstate        (u64)
//!                   +280  _pad          (8 bytes, aligns __reserved to 16)
//!                   +288  __reserved    (4096 bytes, 16-byte aligned):
//!                           +0    fpsimd_context (528 bytes):
//!                                   +0  head.magic = 0x46508001 (FPSIMD_MAGIC)
//!                                   +4  head.size  = 528
//!                                   +8  fpsr       (u32)
//!                                   +12 fpcr       (u32)
//!                                   +16 vregs[32]  (512 bytes: 32 x [low64, high64])
//!                           +528  _aarch64_ctx end marker { magic: 0, size: 0 }
//! ```
//!
//! Note that `struct fpsimd_context` orders its fields `(head, fpsr, fpcr, vregs)`,
//! whereas `struct user_fpsimd_state` / [`FpState`] orders them `(vregs, fpsr, fpcr, _reserved)`.

use rvisor_kernel_abi::signal::{
    FIRST_STD_SIGNAL, KernelSigAction, SA_ONSTACK, SA_RESTORER, SIGBUS, SIGNAL_MAX, SIGSEGV,
    SS_DISABLE, SigInfo, SigSet, SignalStack,
};

use crate::arm64::{ARM64_LAYOUT, FpState, Regs, UserPtRegs, pstate};
use crate::{BuiltSignalFrame, RestoredSignalState, SignalFrameError, SignalFrameLayout};

/// Size of `siginfo_t` in bytes.
pub const SIGINFO_SIZE: usize = SigInfo::SIZE;

/// Size of arm64 `ucontext_t` in bytes.
pub const UCONTEXT_SIZE: usize = 4560;

/// Total size of arm64 `rt_sigframe` (`siginfo_t` + `ucontext_t`) in bytes.
pub const RT_SIGFRAME_SIZE: usize = SIGINFO_SIZE + UCONTEXT_SIZE;

/// Required guest stack and `mcontext` alignment on arm64 (16 bytes).
pub const RT_SIGFRAME_ALIGN: u64 = 16;

/// Byte offset of `siginfo_t` within `rt_sigframe`.
pub const RT_SIGFRAME_INFO_OFFSET: usize = 0;

/// Byte offset of `ucontext_t` within `rt_sigframe`.
pub const RT_SIGFRAME_UC_OFFSET: usize = SIGINFO_SIZE;

/// Field offsets within arm64 `ucontext_t`.
pub const UC_FLAGS_OFFSET: usize = 0;
pub const UC_LINK_OFFSET: usize = 8;
pub const UC_STACK_OFFSET: usize = 16;
pub const UC_SIGMASK_OFFSET: usize = 40;
pub const UC_SIGMASK_TOTAL_SIZE: usize = 128;
pub const UC_MCONTEXT_OFFSET: usize = 176;

/// Size and field offsets within arm64 `struct sigcontext`.
pub const SIGCONTEXT_SIZE: usize = 4384;
pub const SC_FAULT_ADDRESS_OFFSET: usize = 0;
pub const SC_REGS_OFFSET: usize = 8;
pub const SC_SP_OFFSET: usize = 256;
pub const SC_PC_OFFSET: usize = 264;
pub const SC_PSTATE_OFFSET: usize = 272;
pub const SC_RESERVED_OFFSET: usize = 288;
pub const SC_RESERVED_SIZE: usize = 4096;

/// Size and alignment of arm64 `struct _aarch64_ctx` extension records inside `__reserved`.
pub const AARCH64_CTX_HEADER_SIZE: usize = 8;
pub const AARCH64_CTX_ALIGN: usize = 16;

/// Magic number for `struct fpsimd_context` (`uapi/asm/sigcontext.h`).
pub const FPSIMD_MAGIC: u32 = 0x4650_8001;

/// Size and field offsets of `struct fpsimd_context` inside `sigcontext.__reserved`.
pub const FPSIMD_CONTEXT_SIZE: usize = 528;
pub const FPSIMD_FPSR_OFFSET: usize = 8;
pub const FPSIMD_FPCR_OFFSET: usize = 12;
pub const FPSIMD_VREGS_OFFSET: usize = 16;

/// Default offset of the terminating `(0, 0)` `_aarch64_ctx` end marker in newly built frames.
pub const END_MARKER_OFFSET: usize = FPSIMD_CONTEXT_SIZE;

const _: () = {
    assert!(SIGINFO_SIZE == 128);
    assert!(RT_SIGFRAME_SIZE == 4688);
    assert!(RT_SIGFRAME_SIZE.is_multiple_of(RT_SIGFRAME_ALIGN as usize));
    assert!(RT_SIGFRAME_UC_OFFSET.is_multiple_of(RT_SIGFRAME_ALIGN as usize));
    assert!(UC_MCONTEXT_OFFSET.is_multiple_of(RT_SIGFRAME_ALIGN as usize));
    assert!(UC_MCONTEXT_OFFSET + SIGCONTEXT_SIZE == UCONTEXT_SIZE);
    assert!(SC_RESERVED_OFFSET.is_multiple_of(RT_SIGFRAME_ALIGN as usize));
    assert!(SC_RESERVED_OFFSET + SC_RESERVED_SIZE == SIGCONTEXT_SIZE);
    assert!(FPSIMD_CONTEXT_SIZE.is_multiple_of(AARCH64_CTX_ALIGN));
    assert!(FPSIMD_VREGS_OFFSET + 32 * 16 == FPSIMD_CONTEXT_SIZE);
    assert!(END_MARKER_OFFSET + AARCH64_CTX_HEADER_SIZE <= SC_RESERVED_SIZE);
};

/// Validate a guest `PSTATE` value restored via `rt_sigreturn`.
///
/// Accepts valid AArch64 EL0t user-mode `PSTATE` values (including hardware bits
/// such as `SSBS` bit 12 observed in live ARMv8.6-A user state `0x6000_1000`), and
/// rejects any non-EL0t mode bits, `MODE32_BIT`, `DAIF` interrupt mask bits, or
/// architectural `RES0_MASK` bits.
pub const fn validate_user_pstate(raw_pstate: u64) -> Result<u64, SignalFrameError> {
    if (raw_pstate & pstate::FORBIDDEN_MASK) != 0 {
        return Err(SignalFrameError::InvalidProcessorState(raw_pstate));
    }
    Ok(raw_pstate)
}

/// Strictly sanitize an arbitrary `PSTATE` value to safe AArch64 EL0t user mode,
/// preserving only the user `NZCV` condition flags (`raw_pstate & pstate::NZCV_MASK`).
pub const fn sanitize_user_pstate(raw_pstate: u64) -> u64 {
    raw_pstate & pstate::NZCV_MASK
}

/// Verify that a guest `rt_sigframe` base address satisfies arm64 16-byte stack alignment.
pub const fn validate_frame_addr(frame_addr: u64) -> Result<(), SignalFrameError> {
    if !frame_addr.is_multiple_of(RT_SIGFRAME_ALIGN) {
        return Err(SignalFrameError::Misaligned {
            addr: frame_addr,
            align: RT_SIGFRAME_ALIGN,
        });
    }
    Ok(())
}

/// Build an arm64 Linux `rt_sigframe` into the caller-provided buffer `out` (zero heap allocation)
/// and compute the guest layout and signal-handler entry general registers.
///
/// The interrupted task's floating-point/SIMD state (`fp`) is passed separately from
/// `interrupted` general registers; the signal handler enters with clean default FP state.
pub fn build_rt_sigframe_into(
    interrupted: &Regs,
    fp: &FpState,
    siginfo: &SigInfo,
    action: &KernelSigAction,
    old_mask: SigSet,
    altstack: SignalStack,
    out: &mut [u8],
) -> Result<(SignalFrameLayout, Regs), SignalFrameError> {
    if siginfo.signo < FIRST_STD_SIGNAL || siginfo.signo > SIGNAL_MAX {
        return Err(SignalFrameError::InvalidSignal(siginfo.signo));
    }
    if out.len() < RT_SIGFRAME_SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: RT_SIGFRAME_SIZE,
            actual: out.len(),
        });
    }

    let (frame_addr, on_altstack) =
        select_sigframe_addr(interrupted.pt.sp, action.flags, altstack)?;

    let frame = &mut out[..RT_SIGFRAME_SIZE];
    frame.fill(0);

    // 1. siginfo_t at offset 0 (128 bytes).
    write_siginfo(
        &mut frame[RT_SIGFRAME_INFO_OFFSET..RT_SIGFRAME_UC_OFFSET],
        siginfo,
    );

    // 2. ucontext_t at offset 128 (4560 bytes).
    // Note: `altstack` is serialized verbatim; callers (`rvisor-kernel-sys`) populate
    // `SS_ONSTACK` / `SS_DISABLE` in `altstack.flags` when exact `sas_ss_flags(sp)`
    // semantics are required in `uc_stack`.
    let uc = &mut frame[RT_SIGFRAME_UC_OFFSET..RT_SIGFRAME_SIZE];
    write_u64_le(uc, UC_FLAGS_OFFSET, 0);
    write_u64_le(uc, UC_LINK_OFFSET, 0);
    write_signal_stack(&mut uc[UC_STACK_OFFSET..UC_STACK_OFFSET + 24], altstack);
    write_u64_le(uc, UC_SIGMASK_OFFSET, old_mask.0);

    // 3. uc_mcontext (struct sigcontext) at ucontext + 176 (4384 bytes).
    // Only populate `fault_address` for kernel-generated fault signals (`si_code > 0`);
    // user-sent signals (`SI_USER`, `SI_TKILL`, etc., `si_code <= 0`) carry `(si_pid, si_uid)`
    // in `siginfo.fields[0..8]`, not a fault address.
    let sc = &mut uc[UC_MCONTEXT_OFFSET..UC_MCONTEXT_OFFSET + SIGCONTEXT_SIZE];
    let fault_address = if (siginfo.signo == SIGSEGV || siginfo.signo == SIGBUS) && siginfo.code > 0
    {
        siginfo.addr()
    } else {
        0
    };
    write_u64_le(sc, SC_FAULT_ADDRESS_OFFSET, fault_address);
    for (i, &reg) in interrupted.pt.x.iter().enumerate() {
        write_u64_le(sc, SC_REGS_OFFSET + i * 8, reg);
    }
    write_u64_le(sc, SC_SP_OFFSET, interrupted.pt.sp);
    write_u64_le(sc, SC_PC_OFFSET, interrupted.pt.pc);
    write_u64_le(sc, SC_PSTATE_OFFSET, interrupted.pt.pstate);

    // 4. sigcontext.__reserved: fpsimd_context at +0 (528 bytes), (0, 0) end marker at +528.
    let reserved = &mut sc[SC_RESERVED_OFFSET..SC_RESERVED_OFFSET + SC_RESERVED_SIZE];
    write_fpsimd_context(&mut reserved[..FPSIMD_CONTEXT_SIZE], fp);
    write_u32_le(reserved, END_MARKER_OFFSET, 0);
    write_u32_le(reserved, END_MARKER_OFFSET + 4, 0);

    let info_addr = frame_addr + RT_SIGFRAME_INFO_OFFSET as u64;
    let ucontext_addr = frame_addr + RT_SIGFRAME_UC_OFFSET as u64;
    let restorer_addr = if (action.flags & SA_RESTORER) != 0 {
        action.restorer
    } else {
        ARM64_LAYOUT.sigreturn_trampoline_addr
    };

    let layout = SignalFrameLayout {
        frame_addr,
        frame_size: RT_SIGFRAME_SIZE,
        info_addr,
        ucontext_addr,
        restorer_addr,
        on_altstack,
    };

    let mut handler_regs = Regs::default();
    handler_regs.pt.x[0] = siginfo.signo as u64;
    handler_regs.pt.x[1] = info_addr;
    handler_regs.pt.x[2] = ucontext_addr;
    handler_regs.pt.x[30] = restorer_addr;
    handler_regs.pt.sp = frame_addr;
    handler_regs.pt.pc = action.handler;
    handler_regs.pt.pstate = pstate::MODE_EL0T;
    handler_regs.tpidr_el0 = interrupted.tpidr_el0;
    handler_regs.orig_x0 = 0;

    Ok((layout, handler_regs))
}

/// Build an arm64 Linux `rt_sigframe` into an owned buffer along with its guest layout
/// and signal-handler entry general registers.
pub fn build_rt_sigframe(
    interrupted: &Regs,
    fp: &FpState,
    siginfo: &SigInfo,
    action: &KernelSigAction,
    old_mask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame<Regs>, SignalFrameError> {
    let mut bytes = vec![0u8; RT_SIGFRAME_SIZE];
    let (layout, handler_regs) = build_rt_sigframe_into(
        interrupted,
        fp,
        siginfo,
        action,
        old_mask,
        altstack,
        &mut bytes,
    )?;
    Ok(BuiltSignalFrame {
        layout,
        bytes,
        handler_regs,
    })
}

/// Parse an arm64 `ucontext_t` buffer (`>= 4560` bytes) and return the restored general registers,
/// FP/SIMD state, signal mask, and altstack while preserving `current_tpidr_el0`.
///
/// Callers applying `sigmask` to a task should strip uncatchable signals via
/// [`SigSet::without_uncatchable`].
pub fn parse_ucontext(
    ucontext: &[u8],
    current_tpidr_el0: u64,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if ucontext.len() < UCONTEXT_SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: UCONTEXT_SIZE,
            actual: ucontext.len(),
        });
    }

    let altstack = read_signal_stack(&ucontext[UC_STACK_OFFSET..UC_STACK_OFFSET + 24]);
    let sigmask = SigSet(read_u64_le(ucontext, UC_SIGMASK_OFFSET));

    let sc = &ucontext[UC_MCONTEXT_OFFSET..UC_MCONTEXT_OFFSET + SIGCONTEXT_SIZE];
    let mut x = [0u64; 31];
    for (i, slot) in x.iter_mut().enumerate() {
        *slot = read_u64_le(sc, SC_REGS_OFFSET + i * 8);
    }
    let sp = read_u64_le(sc, SC_SP_OFFSET);
    let pc = read_u64_le(sc, SC_PC_OFFSET);
    let raw_pstate = read_u64_le(sc, SC_PSTATE_OFFSET);
    let pstate = validate_user_pstate(raw_pstate)?;

    let reserved = &sc[SC_RESERVED_OFFSET..SC_RESERVED_OFFSET + SC_RESERVED_SIZE];
    let fp = parse_reserved_records(reserved)?;

    let regs = Regs {
        pt: UserPtRegs { x, sp, pc, pstate },
        tpidr_el0: current_tpidr_el0,
        orig_x0: 0,
    };

    Ok(RestoredSignalState {
        regs,
        fp,
        sigmask,
        altstack,
    })
}

/// Parse a full arm64 `rt_sigframe` buffer (`>= 4688` bytes) during `rt_sigreturn`,
/// preserving `current_tpidr_el0`.
pub fn parse_rt_sigframe(
    frame: &[u8],
    current_tpidr_el0: u64,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if frame.len() < RT_SIGFRAME_SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: RT_SIGFRAME_SIZE,
            actual: frame.len(),
        });
    }
    parse_ucontext(
        &frame[RT_SIGFRAME_UC_OFFSET..RT_SIGFRAME_SIZE],
        current_tpidr_el0,
    )
}

/// Validate 16-byte guest `frame_addr` alignment and parse a full arm64 `rt_sigframe` buffer.
pub fn parse_rt_sigframe_at(
    frame_addr: u64,
    frame: &[u8],
    current_tpidr_el0: u64,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    validate_frame_addr(frame_addr)?;
    parse_rt_sigframe(frame, current_tpidr_el0)
}

/// Restore arm64 signal state from a full `rt_sigframe` buffer, preserving
/// `current_regs.tpidr_el0`.
pub fn restore_rt_sigframe(
    frame: &[u8],
    current_regs: &Regs,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    parse_rt_sigframe(frame, current_regs.tpidr_el0)
}

/// Read the `siginfo_t` section from the start of an arm64 `rt_sigframe` buffer.
pub fn read_siginfo(frame: &[u8]) -> Result<SigInfo, SignalFrameError> {
    if frame.len() < SIGINFO_SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: SIGINFO_SIZE,
            actual: frame.len(),
        });
    }
    let mut fields = [0u8; 112];
    fields.copy_from_slice(&frame[16..128]);
    Ok(SigInfo {
        signo: i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]),
        errno: i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]),
        code: i32::from_le_bytes([frame[8], frame[9], frame[10], frame[11]]),
        _pad: 0,
        fields,
    })
}

/// Read `uc_mcontext.fault_address` from a full arm64 `rt_sigframe` buffer.
pub fn read_fault_address(frame: &[u8]) -> Result<u64, SignalFrameError> {
    if frame.len() < RT_SIGFRAME_SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: RT_SIGFRAME_SIZE,
            actual: frame.len(),
        });
    }
    Ok(read_u64_le(
        frame,
        RT_SIGFRAME_UC_OFFSET + UC_MCONTEXT_OFFSET + SC_FAULT_ADDRESS_OFFSET,
    ))
}

fn select_sigframe_addr(
    cur_sp: u64,
    action_flags: u64,
    altstack: SignalStack,
) -> Result<(u64, bool), SignalFrameError> {
    let alt_enabled = (altstack.flags & SS_DISABLE) == 0 && altstack.size > 0;
    let alt_end = if alt_enabled {
        altstack.sp.checked_add(altstack.size)
    } else {
        None
    };
    // Linux `on_sig_stack()` for a descending stack: `(ss_sp, ss_sp + ss_size]`.
    let already_on_alt = alt_end.is_some_and(|end| cur_sp > altstack.sp && cur_sp <= end);
    let use_altstack = (action_flags & SA_ONSTACK) != 0 && alt_enabled;

    if use_altstack {
        let alt_end = alt_end.ok_or(SignalFrameError::AltStackTooSmall)?;
        let top = if already_on_alt { cur_sp } else { alt_end };
        let raw_frame = top
            .checked_sub(RT_SIGFRAME_SIZE as u64)
            .ok_or(SignalFrameError::AltStackTooSmall)?;
        let frame_addr = raw_frame & !(RT_SIGFRAME_ALIGN - 1);
        if frame_addr < altstack.sp {
            return Err(SignalFrameError::AltStackTooSmall);
        }
        Ok((frame_addr, true))
    } else if already_on_alt {
        // Already executing on an enabled altstack (even if the nested handler did
        // not request SA_ONSTACK): match Linux `get_sigframe` and reject underflowing
        // below `altstack.sp`.
        let raw_frame = cur_sp
            .checked_sub(RT_SIGFRAME_SIZE as u64)
            .ok_or(SignalFrameError::AltStackTooSmall)?;
        let frame_addr = raw_frame & !(RT_SIGFRAME_ALIGN - 1);
        if frame_addr < altstack.sp {
            return Err(SignalFrameError::AltStackTooSmall);
        }
        Ok((frame_addr, true))
    } else {
        let raw_frame = cur_sp
            .checked_sub(RT_SIGFRAME_SIZE as u64)
            .ok_or(SignalFrameError::StackOverflow)?;
        let frame_addr = raw_frame & !(RT_SIGFRAME_ALIGN - 1);
        Ok((frame_addr, false))
    }
}

fn parse_reserved_records(reserved: &[u8]) -> Result<FpState, SignalFrameError> {
    let mut offset = 0usize;
    let mut seen_fpsimd: Option<FpState> = None;

    loop {
        if offset + AARCH64_CTX_HEADER_SIZE > SC_RESERVED_SIZE {
            return Err(SignalFrameError::MissingEndMarker);
        }
        if !offset.is_multiple_of(AARCH64_CTX_ALIGN) {
            return Err(SignalFrameError::MalformedContextRecord { offset });
        }

        let magic = read_u32_le(reserved, offset);
        let size = read_u32_le(reserved, offset + 4) as usize;

        if magic == 0 && size == 0 {
            break;
        }
        if magic == 0 || size < AARCH64_CTX_ALIGN || !size.is_multiple_of(AARCH64_CTX_ALIGN) {
            return Err(SignalFrameError::MalformedContextRecord { offset });
        }

        let Some(next_offset) = offset.checked_add(size) else {
            return Err(SignalFrameError::MalformedContextRecord { offset });
        };
        if next_offset > SC_RESERVED_SIZE {
            return Err(SignalFrameError::MalformedContextRecord { offset });
        }

        if magic == FPSIMD_MAGIC {
            if seen_fpsimd.is_some() {
                return Err(SignalFrameError::DuplicateRecord {
                    magic: FPSIMD_MAGIC,
                });
            }
            if size != FPSIMD_CONTEXT_SIZE {
                return Err(SignalFrameError::MalformedContextRecord { offset });
            }
            seen_fpsimd = Some(read_fpsimd_context(&reserved[offset..next_offset]));
        }

        offset = next_offset;
    }

    seen_fpsimd.ok_or(SignalFrameError::MissingFpState)
}

fn write_siginfo(dst: &mut [u8], siginfo: &SigInfo) {
    dst[0..4].copy_from_slice(&siginfo.signo.to_le_bytes());
    dst[4..8].copy_from_slice(&siginfo.errno.to_le_bytes());
    dst[8..12].copy_from_slice(&siginfo.code.to_le_bytes());
    dst[12..16].copy_from_slice(&0u32.to_le_bytes());
    dst[16..128].copy_from_slice(&siginfo.fields);
}

fn write_signal_stack(dst: &mut [u8], stack: SignalStack) {
    write_u64_le(dst, 0, stack.sp);
    write_u32_le(dst, 8, stack.flags);
    write_u32_le(dst, 12, 0);
    write_u64_le(dst, 16, stack.size);
}

fn read_signal_stack(src: &[u8]) -> SignalStack {
    SignalStack {
        sp: read_u64_le(src, 0),
        flags: read_u32_le(src, 8),
        _pad: 0,
        size: read_u64_le(src, 16),
    }
}

fn write_fpsimd_context(dst: &mut [u8], fp: &FpState) {
    write_u32_le(dst, 0, FPSIMD_MAGIC);
    write_u32_le(dst, 4, FPSIMD_CONTEXT_SIZE as u32);
    write_u32_le(dst, FPSIMD_FPSR_OFFSET, fp.fpsr);
    write_u32_le(dst, FPSIMD_FPCR_OFFSET, fp.fpcr);
    for (i, &[lo, hi]) in fp.vregs.iter().enumerate() {
        let base = FPSIMD_VREGS_OFFSET + i * 16;
        write_u64_le(dst, base, lo);
        write_u64_le(dst, base + 8, hi);
    }
}

fn read_fpsimd_context(src: &[u8]) -> FpState {
    let fpsr = read_u32_le(src, FPSIMD_FPSR_OFFSET);
    let fpcr = read_u32_le(src, FPSIMD_FPCR_OFFSET);
    let mut vregs = [[0u64; 2]; 32];
    for (i, slot) in vregs.iter_mut().enumerate() {
        let base = FPSIMD_VREGS_OFFSET + i * 16;
        slot[0] = read_u64_le(src, base);
        slot[1] = read_u64_le(src, base + 8);
    }
    FpState {
        vregs,
        fpsr,
        fpcr,
        _reserved: [0, 0],
    }
}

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

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    buf[off..off + 8].copy_from_slice(&val.to_le_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_abi::signal::{
        BUS_ADRERR, SA_SIGINFO, SEGV_MAPERR, SIGALRM, SIGTERM, SIGUSR1,
    };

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
}
