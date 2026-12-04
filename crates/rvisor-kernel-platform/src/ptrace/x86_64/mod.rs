//! Linux x86-64 `ptrace` [`Platform`] backend.
//!
//! # Design
//!
//! Each guest [`SpaceId`] owns one isolated stub process whose entire virtual
//! address space lives strictly inside [`X86_64_LAYOUT.stub_reserved`]
//! (`[0x0000_7f00_0000_0000, 0x0000_8000_0000_0000)`). All lower user mappings
//! (`< 0x0000_7f00_0000_0000`) and all upper mappings outside the stub's 32 KiB
//! region are unmapped on startup before the stub signals readiness.
//!
//! Inside each stub process:
//! - The thread-group leader runs a tiny position-independent machine-code loop
//!   (never traced) serving synchronous `mmap` / `mprotect` / `munmap` /
//!   `spawn_vcpu` RPCs over an `AF_UNIX` `SOCK_SEQPACKET` socketpair using
//!   `SCM_RIGHTS` for backing file-descriptor passing. Because memory operations
//!   run synchronously on this dedicated control thread, they work from any
//!   warden thread without disturbing any vCPU's live registers or FP/SSE state,
//!   and `protect` / `unmap` return only once the kernel has updated the stub's
//!   page tables and flushed TLBs across all CPUs.
//! - Each [`VcpuId`] binds lazily to a cloned thread inside its target stub
//!   process (`CLONE_VM | CLONE_THREAD | CLONE_SIGHAND | CLONE_FS | CLONE_FILES`),
//!   attached by the vCPU's owning OS thread via `PTRACE_SEIZE` (with
//!   `PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL`) and stopped cleanly at an
//!   `int3` in userspace without ever inducing a process-wide `SIGSTOP`
//!   group-stop.
//! - [`Platform::run`] drives the vCPU directly from its owning OS thread
//!   (`vcpu_thread_movable = false`) using `PTRACE_SETREGS` / `PTRACE_SYSEMU` /
//!   `wait4` / `PTRACE_GETREGS`, transferring only general registers (216-byte
//!   [`UserRegs`] including `fs_base` and `gs_base`) and never touching FP/SSE
//!   state on the trap hot path (Issue #20).

mod affinity;
mod platform;
mod pool;
mod regs;
mod space;
mod spawner;
mod stub_asm;
#[cfg(test)]
mod tests;

pub use platform::PtracePlatform;

use core::ffi::{c_int, c_void};
use core::mem::offset_of;
use std::os::fd::{FromRawFd, OwnedFd, RawFd};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SigInfo};
#[cfg(doc)]
use rvisor_kernel_arch::x86_64::X86_64_LAYOUT;
use rvisor_kernel_arch::x86_64::{CANONICAL_USER_MAX, PAGE_SIZE, UserRegs};
#[cfg(doc)]
use rvisor_kernel_core::{Platform, SpaceId, VcpuId};

use crate::sys::{
    self, __WALL as WALL, AF_UNIX, IoVec, MSG_NOSIGNAL, SCM_RIGHTS, SOCK_CLOEXEC, SOCK_SEQPACKET,
    SOL_SOCKET, SYS_RECVMSG, SYS_SENDMSG, SYS_SOCKETPAIR, WNOHANG,
};

// ---- Linux errno constants (sourced from `rvisor-kernel-abi`) ----
pub(super) const ESRCH: i32 = Errno::ESRCH.raw();
pub(super) const EINTR: i32 = Errno::EINTR.raw();
pub(super) const EIO: i32 = Errno::EIO.raw();
pub(super) const ECHILD: i32 = Errno::ECHILD.raw();
pub(super) const ENOMEM: i32 = Errno::ENOMEM.raw();
pub(super) const EEXIST: i32 = Errno::EEXIST.raw();
pub(super) const EINVAL: i32 = Errno::EINVAL.raw();

/// 47-bit x86-64 Linux `TASK_SIZE_MAX` (`(1 << 47) - PAGE_SIZE`).
pub(super) const TASK_SIZE_MAX: u64 = CANONICAL_USER_MAX - PAGE_SIZE;

// ---- Stub memory layout inside X86_64_LAYOUT.stub_reserved ----
// [0x0000..0x1000) RX  : Stub machine code
// [0x1000..0x2000) --- : Guard page
// [0x2000..0x3000) RW  : IPC scratch buffers
// [0x3000..0x6000) RW  : MM-control thread stack (top = 0x6000)
// [0x6000..0x7000) --- : Guard page
// [0x7000..0x8000) RW  : vCPU bootstrap stack (top = 0x7ff0)
pub(super) const STUB_REGION_SIZE: usize = 0x8000;
pub(super) const STUB_PROBE_STEP: u64 = 0x1_0000;
pub(super) const STUB_CODE_LEN: usize = 0x1000;
pub(super) const STUB_SCRATCH_OFF: usize = 0x2000;
pub(super) const STUB_SCRATCH_AND_STACK_LEN: usize = 0x4000;
pub(super) const STUB_VCPU_STACK_PAGE_OFF: usize = 0x7000;
pub(super) const STUB_VCPU_STACK_TOP_OFF: u64 = 0x7ff0;

// ---- Stub RPC opcodes ----
pub(super) const OP_MMAP: u64 = 1;
pub(super) const OP_MPROTECT: u64 = 2;
pub(super) const OP_MUNMAP: u64 = 3;
pub(super) const OP_SPAWN_VCPU: u64 = 4;

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct StubReq {
    pub(super) op: u64,
    pub(super) addr: u64,
    pub(super) len: u64,
    pub(super) prot: u64,
    pub(super) flags: u64,
    pub(super) offset: u64,
}

#[repr(C)]
#[derive(Copy, Clone, Default)]
pub(super) struct StubResp {
    pub(super) result: i64,
    _extra: u64,
}

#[repr(C)]
struct MsgHdr {
    msg_name: *mut c_void,
    msg_namelen: u32,
    _pad0: u32,
    msg_iov: *mut IoVec,
    msg_iovlen: usize,
    msg_control: *mut c_void,
    msg_controllen: usize,
    msg_flags: c_int,
    _pad1: c_int,
}

#[repr(C)]
struct CmsgFd {
    cmsg_len: usize,
    cmsg_level: c_int,
    cmsg_type: c_int,
    fd: c_int,
    _pad: c_int,
}

const CMSG_LEN_FD: usize = 20;
const CMSG_SPACE_FD: usize = 24;

const _: () = {
    assert!(core::mem::size_of::<StubReq>() == 48);
    assert!(core::mem::size_of::<StubResp>() == 16);
    assert!(core::mem::size_of::<IoVec>() == 16);
    assert!(core::mem::size_of::<MsgHdr>() == 56);
    assert!(offset_of!(MsgHdr, msg_iov) == 16);
    assert!(offset_of!(MsgHdr, msg_iovlen) == 24);
    assert!(offset_of!(MsgHdr, msg_control) == 32);
    assert!(offset_of!(MsgHdr, msg_controllen) == 40);
    assert!(offset_of!(MsgHdr, msg_flags) == 48);
    assert!(core::mem::size_of::<CmsgFd>() == CMSG_SPACE_FD);
    assert!(offset_of!(CmsgFd, cmsg_len) == 0);
    assert!(offset_of!(CmsgFd, cmsg_level) == 8);
    assert!(offset_of!(CmsgFd, cmsg_type) == 12);
    assert!(offset_of!(CmsgFd, fd) == 16);
    assert!(core::mem::size_of::<UserRegs>() == UserRegs::SIZE);
    assert!(core::mem::size_of::<SigInfo>() == SigInfo::SIZE);
};

#[inline(always)]
pub(super) fn ptrace_event(status: i32) -> i32 {
    (status >> 16) & 0xffff
}

pub(super) fn create_socketpair() -> Result<(OwnedFd, OwnedFd), i32> {
    let mut fds = [-1i32; 2];
    // SAFETY: `fds` is a valid 2-element `i32` array for `socketpair(2)`.
    sys::decode_ret(unsafe {
        sys::syscall4(
            SYS_SOCKETPAIR,
            AF_UNIX,
            SOCK_SEQPACKET | SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr() as usize,
        )
    })?;
    // SAFETY: `socketpair` succeeded and returned two fresh owned descriptors.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

pub(super) fn send_stub_req(sock: RawFd, req: &StubReq, fd: Option<RawFd>) -> Result<(), i32> {
    let mut iov = IoVec {
        iov_base: core::ptr::from_ref(req).cast::<u8>().cast_mut(),
        iov_len: core::mem::size_of::<StubReq>(),
    };
    let mut cmsg = CmsgFd {
        cmsg_len: CMSG_LEN_FD,
        cmsg_level: SOL_SOCKET,
        cmsg_type: SCM_RIGHTS,
        fd: fd.unwrap_or(-1),
        _pad: 0,
    };
    let (msg_control, msg_controllen) = if fd.is_some() {
        (
            core::ptr::from_mut(&mut cmsg).cast::<c_void>(),
            CMSG_SPACE_FD,
        )
    } else {
        (core::ptr::null_mut(), 0)
    };
    let msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control,
        msg_controllen,
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock` is a valid socket fd and `msg` points to valid `iov` and `cmsg`.
        let rc = sys::decode_ret(unsafe {
            sys::syscall3(
                SYS_SENDMSG,
                sock as usize,
                core::ptr::from_ref(&msg) as usize,
                MSG_NOSIGNAL,
            )
        });
        match rc {
            Ok(n) if n == core::mem::size_of::<StubReq>() => return Ok(()),
            Ok(_) => return Err(EIO),
            Err(EINTR) => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(super) fn recv_stub_resp(sock: RawFd) -> Result<StubResp, i32> {
    let mut resp = StubResp::default();
    let mut iov = IoVec {
        iov_base: core::ptr::from_mut(&mut resp).cast::<u8>(),
        iov_len: core::mem::size_of::<StubResp>(),
    };
    let mut msg = MsgHdr {
        msg_name: core::ptr::null_mut(),
        msg_namelen: 0,
        _pad0: 0,
        msg_iov: core::ptr::from_mut(&mut iov),
        msg_iovlen: 1,
        msg_control: core::ptr::null_mut(),
        msg_controllen: 0,
        msg_flags: 0,
        _pad1: 0,
    };
    loop {
        // SAFETY: `sock` is a valid socket fd and `msg` points to a writable `StubResp`.
        let rc = sys::decode_ret(unsafe {
            sys::syscall3(
                SYS_RECVMSG,
                sock as usize,
                core::ptr::from_mut(&mut msg) as usize,
                0,
            )
        });
        match rc {
            Ok(n) if n == core::mem::size_of::<StubResp>() => return Ok(resp),
            Ok(_) => return Err(EIO),
            Err(EINTR) => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Kill `tgid` with `SIGKILL` and synchronously reap `tid` with `wait4(__WALL)`.
///
/// For non-leader threads (`tid != tgid`), uses `WALL | WNOHANG` polling with
/// short backoff after `SIGKILL` rather than an unbounded blocking `wait4`: on
/// Linux, if the OS thread that `PTRACE_SEIZE`d `tid` exits concurrently,
/// `exit_ptrace()` unlinks and auto-reaps `tid` without waking another thread
/// sleeping in `wait4(tid, __WALL)` on `signal->wait_chldexit` while sibling
/// tracees remain unreaped. Polling observes `ECHILD` promptly and never wedges.
pub(super) fn kill_and_reap_tid(tgid: i32, tid: i32) {
    let non_leader = tid != tgid;
    let options = if non_leader { WALL | WNOHANG } else { WALL };
    let mut spins: u32 = 0;
    loop {
        match sys::wait4(tid, options) {
            Ok((0, _)) => {
                // `tid` is still tearing down from `SIGKILL` (only possible with `WNOHANG`).
                // Reinforce `SIGKILL` on the first `Ok(0)` as well so a caller racing
                // between `alive.swap(false)` and `Space::destroy()`'s `SIGKILL` never waits.
                if spins == 0 || spins.is_multiple_of(64) {
                    let _ = sys::kill(tgid, SIGKILL);
                }
                if spins < 16 {
                    std::thread::yield_now();
                } else {
                    let us = (50u64 << (spins.saturating_sub(16) / 16).min(5)).min(1_000);
                    std::thread::sleep(std::time::Duration::from_micros(us));
                }
                spins = spins.saturating_add(1);
            }
            Ok((_, status)) => {
                if sys::wifexited(status) || sys::wifsignaled(status) {
                    return;
                }
                // Pending ptrace stop before SIGKILL took effect: reinforce SIGKILL.
                let _ = sys::kill(tgid, SIGKILL);
            }
            Err(ECHILD) => return,
            Err(_) => return,
        }
    }
}
