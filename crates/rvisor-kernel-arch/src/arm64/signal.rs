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
#[path = "signal_test.rs"]
mod tests;
