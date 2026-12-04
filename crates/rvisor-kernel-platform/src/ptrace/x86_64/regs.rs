//! x86-64 ptrace register, FP/XSAVE, siginfo, and vCPU thread teardown helpers.

use core::sync::atomic::Ordering;
use std::sync::OnceLock;

use rvisor_kernel_abi::signal::{SIGTRAP, SigInfo};
use rvisor_kernel_arch::x86_64::{USER_CS, USER_DS, UserRegs, eflags, regset};
use rvisor_kernel_core::PlatformError;

use crate::sys::{
    self, IoVec, PTRACE_CONT, PTRACE_GETREGSET, PTRACE_GETSIGINFO, PTRACE_SETREGSET,
    errno_to_platform_error,
};
use crate::xsave::HostXsave;

use super::space::AttachedThread;
use super::{EIO, ESRCH, STUB_VCPU_STACK_TOP_OFF, kill_and_reap_tid};

// ---- x86-64-only ptrace constants ----
const PTRACE_GETREGS: usize = 12;
const PTRACE_SETREGS: usize = 13;
pub(super) const PTRACE_SYSCALL_STOP: i32 = SIGTRAP | 0x80;

/// `NT_X86_XSTATE`: the whole standard-format XSAVE area.
const NT_X86_XSTATE: usize = 0x202;

#[inline(always)]
pub(super) fn ptrace_getregs(tid: i32, regs: &mut UserRegs) -> Result<(), PlatformError> {
    // SAFETY: `regs` is a valid writable `UserRegs` matching Linux `user_regs_struct`.
    unsafe { sys::ptrace(PTRACE_GETREGS, tid, 0, core::ptr::from_mut(regs) as usize) }
        .map(|_| ())
        .map_err(errno_to_platform_error)
}

#[inline(always)]
pub(super) fn ptrace_setregs(tid: i32, regs: &UserRegs) -> Result<(), PlatformError> {
    // SAFETY: `regs` is a valid readable `UserRegs` matching Linux `user_regs_struct`.
    unsafe { sys::ptrace(PTRACE_SETREGS, tid, 0, core::ptr::from_ref(regs) as usize) }
        .map(|_| ())
        .map_err(errno_to_platform_error)
}

/// `PTRACE_GETREGSET` / `PTRACE_SETREGSET` of the thread's FP regset over all of `buf`:
/// `NT_X86_XSTATE`, or `NT_PRFPREG` on a host without `XSAVE`.
fn ptrace_fp_regset(request: usize, tid: i32, buf: &mut [u8]) -> Result<(), PlatformError> {
    if fp_regset_io(request, tid, buf)? != buf.len() {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(())
}

/// `PTRACE_GETREGSET` / `PTRACE_SETREGSET` over `buf`; the length the kernel used.
fn fp_regset_io(request: usize, tid: i32, buf: &mut [u8]) -> Result<usize, PlatformError> {
    let nt = if HostXsave::get().has_header() {
        NT_X86_XSTATE
    } else {
        regset::NT_PRFPREG
    };
    let mut iov = IoVec {
        iov_base: buf.as_mut_ptr(),
        iov_len: buf.len(),
    };
    // SAFETY: `iov` describes `buf`, valid for reads and writes of `buf.len()` bytes.
    unsafe { sys::ptrace(request, tid, nt, core::ptr::from_mut(&mut iov) as usize) }
        .map_err(errno_to_platform_error)?;
    Ok(iov.iov_len)
}

/// The FP regset's size. `PTRACE_SETREGSET` of `NT_X86_XSTATE` wants exactly the kernel's
/// `fpu_user_cfg.max_size`, which the first `PTRACE_GETREGSET` into a large buffer reports.
fn fp_regset_len(h: &HostXsave, tid: i32) -> Result<usize, PlatformError> {
    static LEN: OnceLock<usize> = OnceLock::new();
    if !h.has_header() {
        return Ok(h.size);
    }
    if let Some(&len) = LEN.get() {
        return Ok(len);
    }
    let len = fp_regset_io(PTRACE_GETREGSET, tid, &mut vec![0u8; 64 * 1024])?;
    if len < h.size {
        return Err(PlatformError::Backend(EIO));
    }
    Ok(*LEN.get_or_init(|| len))
}

/// Read the thread's FP state into `out[..size]` as a `crate::xsave` image.
pub(super) fn ptrace_get_fp(tid: i32, out: &mut [u8]) -> Result<(), PlatformError> {
    let h = HostXsave::get();
    let mut raw = vec![0u8; fp_regset_len(h, tid)?];
    ptrace_fp_regset(PTRACE_GETREGSET, tid, &mut raw)?;
    h.filter(&raw, h.user_mask, out);
    Ok(())
}

/// Load `image` into the thread. Components a guest may not load keep the thread's values.
pub(super) fn ptrace_set_fp(tid: i32, image: &[u8]) -> Result<(), PlatformError> {
    let h = HostXsave::get();
    let mut raw = vec![0u8; fp_regset_len(h, tid)?];
    h.filter(image, h.guest_mask, &mut raw);
    if h.user_mask != h.guest_mask {
        let mut host = vec![0u8; raw.len()];
        ptrace_fp_regset(PTRACE_GETREGSET, tid, &mut host)?;
        h.keep_host_components(&host, &mut raw);
    }
    ptrace_fp_regset(PTRACE_SETREGSET, tid, &mut raw)
}

pub(super) fn ptrace_getsiginfo(tid: i32) -> Result<SigInfo, PlatformError> {
    let mut info = SigInfo::default();
    // SAFETY: `info` is a valid writable 128-byte Linux `siginfo_t`.
    unsafe {
        sys::ptrace(
            PTRACE_GETSIGINFO,
            tid,
            0,
            core::ptr::from_mut(&mut info) as usize,
        )
    }
    .map_err(errno_to_platform_error)?;
    Ok(info)
}

/// Gracefully terminate and reap a single traced vCPU thread via `SYS_exit(0)`
/// without disturbing the owning stub process or any sibling vCPU threads.
pub(super) fn exit_and_reap_vcpu_thread(attached: AttachedThread) {
    let _reap_read = attached
        .space
        .reap_lock
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if attached.space.reaped.load(Ordering::Acquire) {
        // `Space::destroy()` has already killed and reaped all registered
        // `vcpu_tids` and `tgid`; do not call `wait4` on a possibly recycled TID.
        return;
    }
    if !attached.space.alive.load(Ordering::Acquire) {
        // `Space::destroy()` already sent `SIGKILL` to `tgid` and is waiting on
        // `reap_lock.write()`. Reap our own tracee before releasing `reap_lock.read()`
        // so this tracer OS thread cannot exit into `exit_ptrace()` while
        // `Space::destroy()` is waiting on `attached.tid`.
        kill_and_reap_tid(attached.space.tgid, attached.tid);
        attached.space.remove_vcpu_tid(attached.tid);
        return;
    }

    let exit_regs = UserRegs {
        rip: attached.space.template.thread_exit_addr,
        rsp: attached.space.template.base + STUB_VCPU_STACK_TOP_OFF,
        cs: USER_CS,
        ss: USER_DS,
        eflags: eflags::DEFAULT_USER_EFLAGS,
        orig_rax: u64::MAX,
        ..UserRegs::default()
    };

    // If `ptrace_setregs` or `PTRACE_CONT` returns `ESRCH`, a concurrent
    // `SIGKILL` killed `attached.tid`: still loop on `wait4` until confirmed
    // reaped, and ONLY remove `attached.tid` from `vcpu_tids` once reaped.
    let should_reap = match ptrace_setregs(attached.tid, &exit_regs) {
        Ok(()) => {
            // SAFETY: `attached.tid` is stopped and seized by the calling thread.
            match unsafe { sys::ptrace(PTRACE_CONT, attached.tid, 0, 0) } {
                Ok(_) | Err(ESRCH) => true,
                Err(_) => false,
            }
        }
        Err(PlatformError::Backend(ESRCH)) => true,
        Err(_) => false,
    };

    if should_reap {
        attached.space.reap_exiting_vcpu_tid_locked(attached.tid);
    } else if !attached.space.alive.load(Ordering::Acquire) {
        kill_and_reap_tid(attached.space.tgid, attached.tid);
        attached.space.remove_vcpu_tid(attached.tid);
    }
}

/// Sanitize guest `UserRegs` before `PTRACE_SETREGS` so segment selectors,
/// `eflags`, and `orig_rax` are valid for 64-bit user-mode `PTRACE_SYSEMU`.
#[inline(always)]
pub(super) fn prepare_sysemu_regs(regs: &UserRegs) -> UserRegs {
    let mut out = *regs;
    out.cs = USER_CS;
    out.ss = USER_DS;
    out.ds = 0;
    out.es = 0;
    out.fs = 0;
    out.gs = 0;
    out.eflags =
        (regs.eflags & (eflags::PTRACE_MUTABLE_MASK | eflags::ID)) | eflags::DEFAULT_USER_EFLAGS;
    // Prevent Linux syscall-restart logic from ever firing on resume.
    out.orig_rax = u64::MAX;
    out
}
