//! x86-64 (`amd64`) Linux `rt_sigframe` construction and parsing.

use rvisor_kernel_abi::signal::{
    FIRST_STD_SIGNAL, KernelSigAction, SA_ONSTACK, SA_RESTORER, SIGBUS, SIGNAL_MAX, SIGSEGV,
    SS_DISABLE, SigInfo, SigSet, SignalStack,
};

use crate::le::{read_u16_le, read_u32_le, read_u64_le};
use crate::x86_64::{
    FP_STATE_ALIGN, FP_SW_FRAME_OFFSET, FP_XSTATE_MAGIC1, FP_XSTATE_MAGIC2, FP_XSTATE_MAGIC2_SIZE,
    FpState, FpxSwBytes, RED_ZONE_SIZE, Regs, USER_CS, USER_DS, X86_64_LAYOUT, XFEATURE_MASK_FP,
    XFEATURE_MASK_FPSSE, XFEATURE_MASK_SSE, XSAVE_XSTATE_BV_OFFSET, XSTATE_MIN_SIZE, XstateHeader,
    eflags, is_guest_user_addr,
};
use crate::{RestoredSignalState, SignalFrameError};

/// `ucontext.uc_flags` bits (`uapi/asm/ucontext.h`).
pub const UC_FP_XSTATE: u64 = 0x1;
pub const UC_SIGCONTEXT_SS: u64 = 0x2;
pub const UC_STRICT_RESTORE_SS: u64 = 0x4;

/// Exact Linux x86-64 `struct sigcontext` (`uapi/asm/sigcontext.h`, 256 bytes, zero implicit padding).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct SigContext {
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rdi: u64,
    pub rsi: u64,
    pub rbp: u64,
    pub rbx: u64,
    pub rdx: u64,
    pub rax: u64,
    pub rcx: u64,
    pub rsp: u64,
    pub rip: u64,
    pub eflags: u64,
    pub cs: u16,
    pub gs: u16,
    pub fs: u16,
    pub ss: u16,
    pub err: u64,
    pub trapno: u64,
    pub oldmask: u64,
    pub cr2: u64,
    pub fpstate: u64,
    pub reserved1: [u64; 8],
}

impl SigContext {
    pub const SIZE: usize = 256;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        let words = [
            self.r8,
            self.r9,
            self.r10,
            self.r11,
            self.r12,
            self.r13,
            self.r14,
            self.r15,
            self.rdi,
            self.rsi,
            self.rbp,
            self.rbx,
            self.rdx,
            self.rax,
            self.rcx,
            self.rsp,
            self.rip,
            self.eflags,
        ];
        for (i, w) in words.iter().enumerate() {
            out[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        out[144..146].copy_from_slice(&self.cs.to_le_bytes());
        out[146..148].copy_from_slice(&self.gs.to_le_bytes());
        out[148..150].copy_from_slice(&self.fs.to_le_bytes());
        out[150..152].copy_from_slice(&self.ss.to_le_bytes());
        out[152..160].copy_from_slice(&self.err.to_le_bytes());
        out[160..168].copy_from_slice(&self.trapno.to_le_bytes());
        out[168..176].copy_from_slice(&self.oldmask.to_le_bytes());
        out[176..184].copy_from_slice(&self.cr2.to_le_bytes());
        out[184..192].copy_from_slice(&self.fpstate.to_le_bytes());
        for (i, &w) in self.reserved1.iter().enumerate() {
            let off = 192 + i * 8;
            out[off..off + 8].copy_from_slice(&w.to_le_bytes());
        }
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mut reserved1 = [0u64; 8];
        for (i, slot) in reserved1.iter_mut().enumerate() {
            *slot = read_u64_le(bytes, 192 + i * 8);
        }
        Self {
            r8: read_u64_le(bytes, 0),
            r9: read_u64_le(bytes, 8),
            r10: read_u64_le(bytes, 16),
            r11: read_u64_le(bytes, 24),
            r12: read_u64_le(bytes, 32),
            r13: read_u64_le(bytes, 40),
            r14: read_u64_le(bytes, 48),
            r15: read_u64_le(bytes, 56),
            rdi: read_u64_le(bytes, 64),
            rsi: read_u64_le(bytes, 72),
            rbp: read_u64_le(bytes, 80),
            rbx: read_u64_le(bytes, 88),
            rdx: read_u64_le(bytes, 96),
            rax: read_u64_le(bytes, 104),
            rcx: read_u64_le(bytes, 112),
            rsp: read_u64_le(bytes, 120),
            rip: read_u64_le(bytes, 128),
            eflags: read_u64_le(bytes, 136),
            cs: read_u16_le(bytes, 144),
            gs: read_u16_le(bytes, 146),
            fs: read_u16_le(bytes, 148),
            ss: read_u16_le(bytes, 150),
            err: read_u64_le(bytes, 152),
            trapno: read_u64_le(bytes, 160),
            oldmask: read_u64_le(bytes, 168),
            cr2: read_u64_le(bytes, 176),
            fpstate: read_u64_le(bytes, 184),
            reserved1,
        }
    }
}

/// Exact Linux kernel x86-64 `struct ucontext` (`uapi/asm-generic/ucontext.h`, 304 bytes).
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
#[repr(C)]
pub struct UContext {
    pub uc_flags: u64,
    pub uc_link: u64,
    pub uc_stack: SignalStack,
    pub uc_mcontext: SigContext,
    pub uc_sigmask: SigSet,
}

impl UContext {
    pub const SIZE: usize = 304;

    pub fn to_le_bytes(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[0..8].copy_from_slice(&self.uc_flags.to_le_bytes());
        out[8..16].copy_from_slice(&self.uc_link.to_le_bytes());
        out[16..24].copy_from_slice(&self.uc_stack.sp.to_le_bytes());
        out[24..28].copy_from_slice(&self.uc_stack.flags.to_le_bytes());
        out[28..32].copy_from_slice(&self.uc_stack._pad.to_le_bytes());
        out[32..40].copy_from_slice(&self.uc_stack.size.to_le_bytes());
        out[40..296].copy_from_slice(&self.uc_mcontext.to_le_bytes());
        out[296..304].copy_from_slice(&self.uc_sigmask.0.to_le_bytes());
        out
    }

    pub fn from_le_bytes(bytes: &[u8; Self::SIZE]) -> Self {
        let mc_bytes: &[u8; SigContext::SIZE] = bytes[40..296].try_into().unwrap();
        Self {
            uc_flags: read_u64_le(bytes, 0),
            uc_link: read_u64_le(bytes, 8),
            uc_stack: SignalStack {
                sp: read_u64_le(bytes, 16),
                flags: read_u32_le(bytes, 24),
                _pad: read_u32_le(bytes, 28),
                size: read_u64_le(bytes, 32),
            },
            uc_mcontext: SigContext::from_le_bytes(mc_bytes),
            uc_sigmask: SigSet(read_u64_le(bytes, 296)),
        }
    }
}

/// Fixed header size of Linux x86-64 `struct rt_sigframe`:
/// `pretcode` (8) + `ucontext` (304) + `siginfo` (128) = 440 bytes.
pub const RT_SIGFRAME_HEADER_SIZE: usize = 8 + UContext::SIZE + SigInfo::SIZE;

/// The most stack an `rt_sigframe` with an `_fpstate` of `xstate_size` bytes takes below
/// the top of an alternate stack (`AT_MINSIGSTKSZ`).
pub const fn rt_sigframe_max_size(xstate_size: usize) -> u64 {
    (RT_SIGFRAME_HEADER_SIZE + xstate_size + FP_XSTATE_MAGIC2_SIZE) as u64 + FP_STATE_ALIGN + 16
}

/// Built Linux x86-64 `rt_sigframe` ready to write into guest stack memory at `frame_sp`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BuiltSignalFrame {
    /// Handler entry `%rsp` (`(frame_sp + 8) % 16 == 0`); points to `pretcode`.
    pub frame_sp: u64,
    /// Guest address of `ucontext_t` (`frame_sp + 8`, 16-byte aligned; passed in `%rdx`).
    pub ucontext_addr: u64,
    /// Guest address of `siginfo_t` (`frame_sp + 8 + 304`; passed in `%rsi`).
    pub siginfo_addr: u64,
    /// Guest address of 64-byte-aligned `_fpstate` (stored in `uc_mcontext.fpstate`).
    pub fpstate_addr: u64,
    /// Contiguous frame bytes covering `[frame_sp, fpstate_addr + xstate_size + 4)`.
    pub bytes: Vec<u8>,
    /// General register state prepared for entering the signal handler.
    pub handler_regs: Regs,
    /// Clean floating-point / SSE state prepared for entering the signal handler.
    pub handler_fp: FpState,
}

/// Build a Linux x86-64 `rt_sigframe` and compute handler-entry registers and FPU state.
///
/// Layout on the guest stack from lowest address (`frame_sp`) upward:
/// - `[frame_sp .. frame_sp + 8)`: `pretcode` return address (`action.restorer` if `SA_RESTORER`,
///   else `X86_64_LAYOUT.sigreturn_trampoline_addr`)
/// - `[frame_sp + 8 .. frame_sp + 312)`: `ucontext_t` (`UContext`, 304 bytes)
/// - `[frame_sp + 312 .. frame_sp + 440)`: `siginfo_t` (`SigInfo`, 128 bytes)
/// - `[fpstate_addr .. fpstate_addr + 580)`: 64-byte-aligned `struct _xstate`:
///   FXSAVE (0..464) + `_fpx_sw_bytes` (`FP_XSTATE_MAGIC1`, 464..512) +
///   64-byte `XstateHeader` (512..576) + trailing `FP_XSTATE_MAGIC2` (576..580).
///   This is the FXSAVE-only frame; [`build_rt_sigframe_xsave`] carries the extended state.
///
/// Respects the 128-byte System V AMD64 red zone on the normal stack (skipping
/// the red zone ONLY when switching onto an enabled `SA_ONSTACK` altstack), enforces
/// `(handler_rsp + 8) % 16 == 0`, clears `DF`/`TF`/`RF` in `eflags`, and resets
/// handler FPU state to [`FpState::default_user`].
pub fn build_rt_sigframe(
    regs: &Regs,
    fp: &FpState,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    build_frame(regs, FrameFp::Fxsave(fp), action, info, sigmask, altstack)
}

/// [`build_rt_sigframe`] with the whole XSAVE state: `_fpstate` is `xsave`, a
/// standard-format (not compacted) XSAVE image as `Platform::get_fp_state` returns it for
/// an [`super::xsave_fp_layout`], followed by `FP_XSTATE_MAGIC2`. That is the frame Linux writes
/// on a host whose signal frames have `xstate_size == xsave.len()` and
/// `xfeatures == xfeatures`.
pub fn build_rt_sigframe_xsave(
    regs: &Regs,
    xsave: &[u8],
    xfeatures: u64,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    if xsave.len() < XSTATE_MIN_SIZE || u32::try_from(xsave.len() + FP_XSTATE_MAGIC2_SIZE).is_err()
    {
        return Err(SignalFrameError::InvalidFpState);
    }
    let fp = FrameFp::Xsave {
        image: xsave,
        xfeatures,
    };
    build_frame(regs, fp, action, info, sigmask, altstack)
}

enum FrameFp<'a> {
    Fxsave(&'a FpState),
    Xsave { image: &'a [u8], xfeatures: u64 },
}

fn build_frame(
    regs: &Regs,
    fp: FrameFp<'_>,
    action: &KernelSigAction,
    info: &SigInfo,
    sigmask: SigSet,
    altstack: SignalStack,
) -> Result<BuiltSignalFrame, SignalFrameError> {
    let xstate_size = match fp {
        FrameFp::Fxsave(_) => XSTATE_MIN_SIZE,
        FrameFp::Xsave { image, .. } => image.len(),
    };
    let fpstate_total = xstate_size + FP_XSTATE_MAGIC2_SIZE;
    if info.signo < FIRST_STD_SIGNAL || info.signo > SIGNAL_MAX {
        return Err(SignalFrameError::InvalidSignal(info.signo));
    }
    if !is_guest_user_addr(action.handler) {
        return Err(SignalFrameError::InvalidAddress(action.handler));
    }

    let pretcode = if (action.flags & SA_RESTORER) != 0 {
        action.restorer
    } else {
        X86_64_LAYOUT.sigreturn_trampoline_addr
    };
    if !is_guest_user_addr(pretcode) {
        return Err(SignalFrameError::InvalidAddress(pretcode));
    }

    let alt_enabled = (altstack.flags & SS_DISABLE) == 0 && altstack.size > 0;
    let alt_end = if alt_enabled {
        altstack
            .sp
            .checked_add(altstack.size)
            .ok_or(SignalFrameError::AltStackTooSmall)?
    } else {
        0
    };
    // Match Linux `on_sig_stack(sp)`: downward-growing stack occupies `(ss_sp, ss_sp + ss_size]`.
    let on_altstack = alt_enabled && regs.rsp > altstack.sp && regs.rsp <= alt_end;
    let switch_to_altstack = (action.flags & SA_ONSTACK) != 0 && alt_enabled && !on_altstack;

    // Skip the 128-byte System V red zone ONLY when switching onto a fresh altstack.
    let base_sp = if switch_to_altstack {
        alt_end
    } else {
        regs.rsp
            .checked_sub(RED_ZONE_SIZE)
            .ok_or(SignalFrameError::StackOverflow)?
    };

    // Place 64-byte-aligned _fpstate (XSAVE image + trailing FP_XSTATE_MAGIC2) below base_sp.
    let fpstate_raw =
        base_sp
            .checked_sub(fpstate_total as u64)
            .ok_or(if switch_to_altstack || on_altstack {
                SignalFrameError::AltStackTooSmall
            } else {
                SignalFrameError::StackOverflow
            })?;
    let fpstate_addr = fpstate_raw & !(FP_STATE_ALIGN - 1);
    let fpstate_end = fpstate_addr
        .checked_add(fpstate_total as u64)
        .ok_or(SignalFrameError::StackOverflow)?;

    // Place pretcode + ucontext + siginfo below fpstate with (frame_sp + 8) % 16 == 0.
    let frame_raw = fpstate_addr
        .checked_sub(RT_SIGFRAME_HEADER_SIZE as u64)
        .ok_or(if switch_to_altstack || on_altstack {
            SignalFrameError::AltStackTooSmall
        } else {
            SignalFrameError::StackOverflow
        })?;
    let frame_sp =
        (frame_raw & !15u64)
            .checked_sub(8)
            .ok_or(if switch_to_altstack || on_altstack {
                SignalFrameError::AltStackTooSmall
            } else {
                SignalFrameError::StackOverflow
            })?;

    if (switch_to_altstack || on_altstack) && frame_sp < altstack.sp {
        return Err(SignalFrameError::AltStackTooSmall);
    }

    let total_len_u64 = fpstate_end
        .checked_sub(frame_sp)
        .ok_or(SignalFrameError::StackOverflow)?;
    if !X86_64_LAYOUT.is_user_mappable(frame_sp, total_len_u64) {
        return Err(SignalFrameError::StackOverflow);
    }

    let ucontext_addr = frame_sp + 8;
    let siginfo_addr = ucontext_addr + UContext::SIZE as u64;

    // Only populate `cr2` for kernel-generated fault signals (`si_code > 0`);
    // user-sent signals (`SI_USER`, `SI_TKILL`, etc., `si_code <= 0`) carry
    // `(si_pid, si_uid)` in `info.fields[0..8]`, not a faulting address.
    let cr2 = if (info.signo == SIGSEGV || info.signo == SIGBUS) && info.code > 0 {
        info.addr()
    } else {
        0
    };

    let sigcontext = SigContext {
        r8: regs.r8,
        r9: regs.r9,
        r10: regs.r10,
        r11: regs.r11,
        r12: regs.r12,
        r13: regs.r13,
        r14: regs.r14,
        r15: regs.r15,
        rdi: regs.rdi,
        rsi: regs.rsi,
        rbp: regs.rbp,
        rbx: regs.rbx,
        rdx: regs.rdx,
        rax: regs.rax,
        rcx: regs.rcx,
        rsp: regs.rsp,
        rip: regs.rip,
        eflags: regs.eflags,
        cs: regs.cs as u16,
        gs: 0,
        fs: 0,
        ss: regs.ss as u16,
        err: 0,
        trapno: 0,
        oldmask: sigmask.0,
        cr2,
        fpstate: fpstate_addr,
        reserved1: [0; 8],
    };

    let ucontext = UContext {
        uc_flags: UC_FP_XSTATE | UC_SIGCONTEXT_SS | UC_STRICT_RESTORE_SS,
        uc_link: 0,
        uc_stack: altstack,
        uc_mcontext: sigcontext,
        uc_sigmask: sigmask,
    };

    let total_len = usize::try_from(total_len_u64).map_err(|_| SignalFrameError::StackOverflow)?;
    let mut bytes = vec![0u8; total_len];

    // Write pretcode, ucontext, siginfo.
    bytes[0..8].copy_from_slice(&pretcode.to_le_bytes());
    bytes[8..8 + UContext::SIZE].copy_from_slice(&ucontext.to_le_bytes());
    let siginfo_off = 8 + UContext::SIZE;
    bytes[siginfo_off..siginfo_off + 4].copy_from_slice(&info.signo.to_le_bytes());
    bytes[siginfo_off + 4..siginfo_off + 8].copy_from_slice(&info.errno.to_le_bytes());
    bytes[siginfo_off + 8..siginfo_off + 12].copy_from_slice(&info.code.to_le_bytes());
    bytes[siginfo_off + 12..siginfo_off + 16].copy_from_slice(&info._pad.to_le_bytes());
    bytes[siginfo_off + 16..siginfo_off + SigInfo::SIZE].copy_from_slice(&info.fields);

    // Write `struct _xstate`:
    // - 0..464: FXSAVE state
    // - 464..512: `_fpx_sw_bytes` (`magic1 = FP_XSTATE_MAGIC1`, `xstate_size`, `extended_size = xstate_size + 4`)
    // - 512..576: 64-byte `XstateHeader` (`xfeatures` always has FP | SSE, as Linux sets them; rest zero)
    // - 576..xstate_size: extended state components (XSAVE layout only)
    // - xstate_size..+4: `FP_XSTATE_MAGIC2`
    let fp_off = (fpstate_addr - frame_sp) as usize;
    let fpstate = &mut bytes[fp_off..fp_off + fpstate_total];
    let (frame_xfeatures, xstate_bv) = match fp {
        FrameFp::Fxsave(fp) => {
            fpstate[..FP_SW_FRAME_OFFSET].copy_from_slice(&fp.to_le_bytes()[..FP_SW_FRAME_OFFSET]);
            (XFEATURE_MASK_FPSSE, XFEATURE_MASK_FPSSE)
        }
        FrameFp::Xsave { image, xfeatures } => {
            fpstate[..xstate_size].copy_from_slice(image);
            let bv = read_u64_le(image, XSAVE_XSTATE_BV_OFFSET) & xfeatures;
            (xfeatures, bv | XFEATURE_MASK_FPSSE)
        }
    };
    let sw_bytes = FpxSwBytes {
        magic1: FP_XSTATE_MAGIC1,
        extended_size: fpstate_total as u32,
        xfeatures: frame_xfeatures,
        xstate_size: xstate_size as u32,
        padding: [0; 7],
    };
    fpstate[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE].copy_from_slice(&sw_bytes.to_le_bytes());
    let xstate_hdr = XstateHeader {
        xfeatures: xstate_bv,
        xcomp_bv: 0,
        reserved: [0; 6],
    };
    fpstate[FpState::FXSAVE_SIZE..XSTATE_MIN_SIZE].copy_from_slice(&xstate_hdr.to_le_bytes());
    fpstate[xstate_size..].copy_from_slice(&FP_XSTATE_MAGIC2.to_le_bytes());

    // Prepare handler entry registers (preserving TLS fs_base/gs_base and ds/es).
    let mut handler_regs = *regs;
    handler_regs.rdi = info.signo as u64;
    handler_regs.rsi = siginfo_addr;
    handler_regs.rdx = ucontext_addr;
    handler_regs.rax = 0;
    handler_regs.rip = action.handler;
    handler_regs.rsp = frame_sp;
    handler_regs.orig_rax = u64::MAX;
    handler_regs.cs = USER_CS;
    handler_regs.ss = USER_DS;
    handler_regs.eflags = eflags::sanitize_for_sigreturn(regs.eflags, regs.eflags)
        & !(eflags::DF | eflags::TF | eflags::RF);

    Ok(BuiltSignalFrame {
        frame_sp,
        ucontext_addr,
        siginfo_addr,
        fpstate_addr,
        bytes,
        handler_regs,
        handler_fp: FpState::default_user(),
    })
}

/// Parse a Linux x86-64 `rt_sigframe` starting at `ucontext_addr` (`%rsp` at
/// `SYS_RT_SIGRETURN` entry, immediately after the handler's `ret` popped `pretcode`).
///
/// `frame_bytes` must contain the guest stack bytes beginning at `ucontext_addr`
/// through at least the end of the referenced `_fpstate` (when `uc_mcontext.fpstate != 0`).
/// If a guest relocated `uc_mcontext.fpstate` outside the contiguous frame slice,
/// read the `ucontext` and `_fpstate` regions separately and call [`parse_rt_sigframe_split`].
pub fn parse_rt_sigframe(
    current_regs: &Regs,
    ucontext_addr: u64,
    frame_bytes: &[u8],
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if frame_bytes.len() < UContext::SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: UContext::SIZE,
            actual: frame_bytes.len(),
        });
    }

    let uc_arr: &[u8; UContext::SIZE] = frame_bytes[..UContext::SIZE].try_into().unwrap();
    let uc = UContext::from_le_bytes(uc_arr);
    let fpstate_ptr = uc.uc_mcontext.fpstate;

    let fp_slice = if fpstate_ptr == 0 {
        None
    } else {
        if !is_guest_user_addr(fpstate_ptr) {
            return Err(SignalFrameError::InvalidAddress(fpstate_ptr));
        }
        if !fpstate_ptr.is_multiple_of(16) {
            return Err(SignalFrameError::Misaligned {
                addr: fpstate_ptr,
                align: 16,
            });
        }
        let fp_off_u64 = fpstate_ptr
            .checked_sub(ucontext_addr)
            .ok_or(SignalFrameError::InvalidFpState)?;
        let fp_off = usize::try_from(fp_off_u64).map_err(|_| SignalFrameError::InvalidFpState)?;
        if fp_off
            .checked_add(FpState::FXSAVE_SIZE)
            .is_none_or(|end| end > frame_bytes.len())
        {
            return Err(SignalFrameError::InvalidFpState);
        }
        Some(&frame_bytes[fp_off..])
    };

    parse_rt_sigframe_split(current_regs, &frame_bytes[..UContext::SIZE], fp_slice)
}

/// Parse a Linux x86-64 `rt_sigframe` from separate `ucontext` and optional `_fpstate` slices.
///
/// Strictly validates canonical guest-user addresses (`< X86_64_LAYOUT.guest_max_addr`)
/// for `rip`/`rsp`, sanitizes `eflags` via [`eflags::FIX_EFLAGS`] (preserving `IF` and
/// never allowing `IOPL`, `VM`, `VIF`, `VIP`, `NT`, or reserved bits), enforces CPL=3
/// (`cs = USER_CS`, `ss = USER_DS`), sets `orig_rax = u64::MAX`, validates
/// `_fpx_sw_bytes`, `XstateHeader` (512..576), and trailing `FP_XSTATE_MAGIC2` when
/// present, sanitizes `mxcsr` without trusting untrusted guest `mxcsr_mask`, and strips
/// uncatchable signals (`SIGKILL`/`SIGSTOP`) from `sigmask`.
pub fn parse_rt_sigframe_split(
    current_regs: &Regs,
    ucontext_bytes: &[u8],
    fpstate_bytes: Option<&[u8]>,
) -> Result<RestoredSignalState<Regs, FpState>, SignalFrameError> {
    if ucontext_bytes.len() < UContext::SIZE {
        return Err(SignalFrameError::BufferTooSmall {
            expected: UContext::SIZE,
            actual: ucontext_bytes.len(),
        });
    }

    let uc_arr: &[u8; UContext::SIZE] = ucontext_bytes[..UContext::SIZE].try_into().unwrap();
    let uc = UContext::from_le_bytes(uc_arr);
    let mc = &uc.uc_mcontext;

    if !is_guest_user_addr(mc.rip) {
        return Err(SignalFrameError::InvalidAddress(mc.rip));
    }
    if !is_guest_user_addr(mc.rsp) {
        return Err(SignalFrameError::InvalidAddress(mc.rsp));
    }

    // Preserve TLS bases and segment registers not stored in sigcontext.
    let mut restored = *current_regs;
    restored.r8 = mc.r8;
    restored.r9 = mc.r9;
    restored.r10 = mc.r10;
    restored.r11 = mc.r11;
    restored.r12 = mc.r12;
    restored.r13 = mc.r13;
    restored.r14 = mc.r14;
    restored.r15 = mc.r15;
    restored.rdi = mc.rdi;
    restored.rsi = mc.rsi;
    restored.rbp = mc.rbp;
    restored.rbx = mc.rbx;
    restored.rdx = mc.rdx;
    restored.rax = mc.rax;
    restored.rcx = mc.rcx;
    restored.rsp = mc.rsp;
    restored.rip = mc.rip;
    restored.eflags = eflags::sanitize_for_sigreturn(current_regs.eflags, mc.eflags);
    // Strictly enforce CPL=3 standard 64-bit user selectors.
    restored.cs = USER_CS;
    restored.ss = USER_DS;
    restored.orig_rax = u64::MAX;

    let fp = match fpstate_bytes {
        None => FpState::default_user(),
        Some(fp_bytes) => parse_and_sanitize_fpstate(fp_bytes)?,
    };

    Ok(RestoredSignalState {
        regs: restored,
        fp,
        sigmask: uc.uc_sigmask.without_uncatchable(),
        altstack: uc.uc_stack,
    })
}

fn parse_and_sanitize_fpstate(fp_bytes: &[u8]) -> Result<FpState, SignalFrameError> {
    if fp_bytes.len() < FpState::FXSAVE_SIZE {
        return Err(SignalFrameError::InvalidFpState);
    }

    let sw_arr: &[u8; FpxSwBytes::SIZE] = fp_bytes[FP_SW_FRAME_OFFSET..FpState::FXSAVE_SIZE]
        .try_into()
        .unwrap();
    let sw = FpxSwBytes::from_le_bytes(sw_arr);
    let mut restore = XFEATURE_MASK_FPSSE;
    if sw.magic1 == FP_XSTATE_MAGIC1 {
        let xstate_size = sw.xstate_size as usize;
        let extended_size = sw.extended_size as usize;
        if xstate_size < XSTATE_MIN_SIZE {
            return Err(SignalFrameError::InvalidFpState);
        }
        let expected_ext = xstate_size
            .checked_add(FP_XSTATE_MAGIC2_SIZE)
            .ok_or(SignalFrameError::InvalidFpState)?;
        if extended_size != expected_ext || extended_size > fp_bytes.len() {
            return Err(SignalFrameError::InvalidFpState);
        }
        let hdr_arr: &[u8; XstateHeader::SIZE] = fp_bytes[FpState::FXSAVE_SIZE..XSTATE_MIN_SIZE]
            .try_into()
            .unwrap();
        let hdr = XstateHeader::from_le_bytes(hdr_arr);
        if hdr.xcomp_bv != 0 || hdr.reserved != [0; 6] {
            return Err(SignalFrameError::InvalidFpState);
        }
        let magic2 = read_u32_le(fp_bytes, xstate_size);
        if magic2 != FP_XSTATE_MAGIC2 {
            return Err(SignalFrameError::InvalidFpState);
        }
        // XRSTOR initialises a component whose `xstate_bv` bit the handler cleared.
        restore = hdr.xfeatures & sw.xfeatures;
    } else if sw.magic1 != 0 {
        return Err(SignalFrameError::InvalidFpState);
    }

    let fx_arr: &[u8; FpState::FXSAVE_SIZE] = fp_bytes[..FpState::FXSAVE_SIZE].try_into().unwrap();
    let mut fp = FpState::from_le_bytes(fx_arr);
    if restore & XFEATURE_MASK_FP == 0 {
        let init = FpState::default_user();
        (fp.fcw, fp.fsw, fp.ftw, fp.fop) = (init.fcw, 0, 0, 0);
        (fp.rip, fp.rdp, fp.st_space) = (0, 0, init.st_space);
    }
    if restore & XFEATURE_MASK_SSE == 0 {
        fp.xmm_space = [[0; 2]; 16];
    }
    // Keep hardware- and software-reserved areas zero for deterministic snapshot bytes.
    fp._reserved = [0; 12];
    fp.sw_reserved = [0; 12];
    fp.sanitize_mxcsr();
    Ok(fp)
}

#[cfg(test)]
#[path = "signal_test.rs"]
mod tests;
