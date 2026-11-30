//! Linux `aarch64` `ptrace` [`Platform`] backend.
//!
//! Each guest address space ([`SpaceId`]) owns a dedicated stub process whose single code
//! page lives strictly inside [`ARM64_LAYOUT.stub_reserved`](rvisor_kernel_arch::arm64::ARM64_LAYOUT).
//!
//! ## Tracer thread ownership & `Send + Sync` soundness
//!
//! Linux `ptrace` binds every tracee strictly to the OS thread that attached to
//! it, and `PTRACE_O_EXITKILL` kills the tracee if that tracer OS thread exits.
//! Because this backend advertises `vcpu_thread_movable = true` and `Platform`
//! is `Send + Sync`, callers may drive any `VcpuId` from arbitrary Rust threads
//! (including short-lived `std::thread::scope` workers) and destroy spaces from
//! any thread:
//! - One dedicated control OS thread (`CtrlHandle`) creates and owns the stub
//!   thread-group leader (`stub_pid`) with `PR_SET_PDEATHSIG(SIGKILL)` and
//!   `PTRACE_O_EXITKILL`, serving synchronous `map`/`protect`/`unmap`/`clone`
//!   and deterministic kill+reap on `Drop`.
//! - Execution stub threads (`ExecRunner`) are cloned lazily inside `stub_pid`'s
//!   `mm_struct`, each owned by a dedicated runner OS thread parked on a Linux
//!   futex (`Mutex` + `Condvar`). On `AddressSpace::drop`, every runner detaches
//!   its `exec_tid` with `SIGSTOP` and joins before the control thread sends
//!   `SIGKILL` and reaps `stub_pid`, guaranteeing zero zombies and zero hangs.

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, PROT_EXEC, PROT_NONE, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{
    SEGV_ACCERR, SEGV_MAPERR, SIG_SETMASK, SIGCHLD, SIGKILL, SIGSEGV, SIGSTOP, SIGTRAP, SIGURG,
    SigInfo,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, Arm64, FpState, UserPtRegs, regset};
use rvisor_kernel_arch::{AddressSpaceLayout, Arch, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, SpaceId, VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::sys;

use super::{prot_to_linux, resolve_device_range, resolve_map_source, validate_guest_range};

/// Linux `NT_ARM_SYSTEM_CALL` ptrace regset (`uapi/linux/elf.h`), writing a 4-byte
/// `int` to `pt_regs->syscallno` (writing `-1` clears `in_syscall(regs)` without
/// altering `x8`).
const NT_ARM_SYSTEM_CALL: usize = 0x404;

/// Signal bit OR'd into `WSTOPSIG` by Linux when `PTRACE_O_TRACESYSGOOD` is set.
const SYSCALL_STOP_BIT: i32 = 0x80;

/// Signal used by [`PtracePlatform::kick`] to interrupt a running stub thread.
///
/// Default disposition is ignore (`SIGCHLD`), and `ptrace` always intercepts it
/// before delivery when unmasked.
const SIG_KICK: i32 = SIGCHLD;

/// Signal used by the arm64 `PTRACE_SYSEMU` `x7` clobber workaround to force a
/// signal-delivery-stop right after syscall entry (before the next guest insn).
///
/// Distinct from [`SIG_KICK`] so concurrent kicks and `x7` workarounds never collide.
const SIG_X7_WORKAROUND: i32 = SIGURG;

// Position-independent AArch64 stub machine code copied into a single RX page
// inside `ARM64_LAYOUT.stub_reserved`. Uses zero stack memory so the stub can
// unmap everything outside its own code page.
global_asm!(
    ".pushsection .text.rvisor_ptrace_stub, \"ax\", @progbits",
    ".balign 16",
    ".globl __rvisor_ptrace_stub_start",
    ".hidden __rvisor_ptrace_stub_start",
    ".globl __rvisor_ptrace_stub_syscall",
    ".hidden __rvisor_ptrace_stub_syscall",
    ".globl __rvisor_ptrace_stub_end",
    ".hidden __rvisor_ptrace_stub_end",
    "__rvisor_ptrace_stub_start:",
    // x7 = expected parent TGID (ppid) passed from `clone_to_stub`.
    // 1. prctl(PR_SET_PDEATHSIG = 1, SIGKILL = 9, 0, 0, 0)
    "mov x0, #1",
    "mov x1, #9",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",
    "svc #0",
    "cmn x0, #4095",
    "b.hs 2f",
    // 1b. prctl(PR_PAC_SET_ENABLED_KEYS = 60, APIA|APIB|APDA|APDB, 0, 0, 0): guest pointer
    //     signatures must not depend on this process's keys (ignore error: no PAC on host).
    "mov x0, #60",
    "mov x1, #15",
    "mov x2, #0",
    "mov x3, #0",
    "mov x4, #0",
    "mov x8, #167",
    "svc #0",
    // 2. Verify parent did not exit before PR_SET_PDEATHSIG took effect.
    "mov x8, #173", // SYS_GETPPID
    "svc #0",
    "cmp x0, x7",
    "b.ne 3f",
    // 3. Detach from parent session/process group (ignore error).
    "mov x8, #157", // SYS_SETSID
    "svc #0",
    // 4. Unmask all signals: rt_sigprocmask(SIG_SETMASK = 2, &zero_mask, NULL, 8)
    "mov x0, #2",
    "adr x1, 4f",
    "mov x2, #0",
    "mov x3, #8",
    "mov x8, #135", // SYS_RT_SIGPROCMASK
    "svc #0",
    "cmn x0, #4095",
    "b.hs 2f",
    // 5. getpid() -> x0
    "mov x8, #172", // SYS_GETPID
    "svc #0",
    "cmp x0, #0",
    "b.lt 2f",
    // 6. kill(pid, SIGSTOP = 19) to wait for tracer PTRACE_ATTACH.
    //    This `svc #0` + `brk #0` pair is also reused for tracer-injected syscalls.
    "mov x1, #19",
    "mov x8, #129", // SYS_KILL
    "__rvisor_ptrace_stub_syscall:",
    "svc #0",
    "1:",
    "brk #0",
    "b 1b",
    "2:",
    // Exit with -errno on setup failure.
    "neg x0, x0",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    "3:",
    // Parent died before PR_SET_PDEATHSIG.
    "mov x0, #1",
    "mov x8, #94", // SYS_EXIT_GROUP
    "svc #0",
    "brk #1",
    ".balign 8",
    "4:",
    ".quad 0",
    "__rvisor_ptrace_stub_end:",
    ".popsection",
);

unsafe extern "C" {
    static __rvisor_ptrace_stub_start: u8;
    static __rvisor_ptrace_stub_syscall: u8;
    static __rvisor_ptrace_stub_end: u8;
}

#[derive(Copy, Clone, Debug)]
struct StubPage {
    start: usize,
    len: usize,
    syscall_pc: usize,
}

impl StubPage {
    #[inline]
    const fn end(self) -> usize {
        self.start + self.len
    }
}

/// Ensure the stub code page is mapped read+exec strictly inside
/// `ARM64_LAYOUT.stub_reserved`, once per process.
fn ensure_stub_page() -> Result<StubPage, PlatformError> {
    static STUB_PAGE: OnceLock<Result<StubPage, i32>> = OnceLock::new();
    let res = STUB_PAGE.get_or_init(init_stub_page);
    (*res).map_err(PlatformError::Backend)
}

fn init_stub_page() -> Result<StubPage, i32> {
    let page_size = sys::host_page_size().max(ARM64_LAYOUT.page_size as usize);
    let start_sym = (&raw const __rvisor_ptrace_stub_start) as usize;
    let syscall_sym = (&raw const __rvisor_ptrace_stub_syscall) as usize;
    let end_sym = (&raw const __rvisor_ptrace_stub_end) as usize;
    let stub_len = end_sym - start_sym;
    let syscall_off = syscall_sym - start_sym;
    assert!(
        stub_len > 0 && stub_len <= page_size && syscall_off < stub_len,
        "ptrace stub code ({stub_len} bytes) must fit inside one page"
    );

    let map_len = stub_len.next_multiple_of(page_size);
    let probe_start = ARM64_LAYOUT.stub_reserved.start as usize;
    // Stay in the lower 1 TiB of `stub_reserved` (`[0x7f00_0000_0000, 0x8000_0000_0000)`)
    // first so it stays clear of PIE binaries (`0xaaaa_...`) and libs (`0xffff_...`)
    // and fits even 47-bit VA ceilings.
    let probe_limit = (probe_start + 4096 * page_size).min(ARM64_LAYOUT.stub_reserved.end as usize);

    let mut cand = probe_start;
    let mut mapped: Option<usize> = None;
    let mut last_errno = Errno::ENOMEM.raw();

    while cand.checked_add(map_len).is_some_and(|e| e <= probe_limit) {
        // SAFETY: `MAP_FIXED_NOREPLACE` fails with `EEXIST` rather than overwriting
        // any existing mapping, so probing cannot corrupt warden memory.
        match unsafe {
            sys::mmap(
                cand,
                map_len,
                (PROT_READ | PROT_WRITE) as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED_NOREPLACE) as usize,
                -1,
                0,
            )
        } {
            Ok(addr) if addr == cand => {
                mapped = Some(addr);
                break;
            }
            Ok(other) => {
                // Kernel ignored hint (older kernel without MAP_FIXED_NOREPLACE): unmap and fail.
                let _ = unsafe { sys::munmap(other, map_len) };
                last_errno = Errno::EEXIST.raw();
            }
            Err(e) => {
                last_errno = e;
            }
        }
        cand += page_size;
    }

    let stub_addr = mapped.ok_or(last_errno)?;
    assert!(
        ARM64_LAYOUT
            .stub_reserved
            .contains_range(stub_addr as u64, map_len as u64),
        "stub page must live strictly inside ARM64_LAYOUT.stub_reserved"
    );

    // SAFETY: `stub_addr` is a freshly mapped RW anonymous page of `map_len >= stub_len` bytes,
    // and `start_sym..end_sym` is our static stub machine code in `.text`.
    unsafe {
        core::ptr::copy_nonoverlapping(start_sym as *const u8, stub_addr as *mut u8, stub_len);
        flush_icache_range(stub_addr, stub_len);
        if let Err(e) = sys::mprotect(stub_addr, map_len, (PROT_READ | PROT_EXEC) as usize) {
            let _ = sys::munmap(stub_addr, map_len);
            return Err(e);
        }
    }

    Ok(StubPage {
        start: stub_addr,
        len: map_len,
        syscall_pc: stub_addr + syscall_off,
    })
}

/// Clean D-cache to PoU and invalidate I-cache for `[start, start + len)` on AArch64.
///
/// # Safety
/// `[start, start + len)` must be mapped readable in the current address space.
unsafe fn flush_icache_range(start: usize, len: usize) {
    let ctr: u64;
    unsafe {
        asm!("mrs {ctr}, ctr_el0", ctr = out(reg) ctr, options(nomem, nostack, preserves_flags));
    }
    let dline = 4usize << ((ctr >> 16) & 0xf);
    let iline = 4usize << (ctr & 0xf);
    let end = start + len;

    let mut addr = start & !(dline - 1);
    while addr < end {
        unsafe {
            asm!("dc cvau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += dline;
    }
    unsafe {
        asm!("dsb ish", options(nostack, preserves_flags));
    }

    let mut addr = start & !(iline - 1);
    while addr < end {
        unsafe {
            asm!("ic ivau, {a}", a = in(reg) addr, options(nostack, preserves_flags));
        }
        addr += iline;
    }
    unsafe {
        asm!("dsb ish", "isb", options(nostack, preserves_flags));
    }
}

/// Raw `clone(2)` that jumps directly to `stub_addr` in the child without
/// touching the stack, libc, or any Rust lock.
///
/// # Safety
/// `stub_addr` must point to our executable stub entry code mapped inside
/// `ARM64_LAYOUT.stub_reserved`.
#[inline(never)]
unsafe fn clone_to_stub(flags: usize, stub_addr: usize, expected_ppid: usize) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            // Child executes zero stack/memory instructions and branches directly into stub.
            "mov x7, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") 0usize,
            in("x2") 0usize,
            in("x3") 0usize,
            in("x4") 0usize,
            in("x9") stub_addr,
            in("x10") expected_ppid,
            options(nostack),
        );
    }
    ret
}

// ============================================================================
// Ptrace regset & signal helpers
// ============================================================================

#[inline]
fn get_pt_regs(tid: i32, out: &mut UserPtRegs) -> Result<(), PlatformError> {
    let expected_len = core::mem::size_of::<UserPtRegs>();
    let mut iov = sys::IoVec {
        iov_base: (out as *mut UserPtRegs).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `UserPtRegs` (272 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_PRSTATUS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(PlatformError::Backend)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    Ok(())
}

#[inline]
fn set_pt_regs(tid: i32, regs: &UserPtRegs) -> Result<(), PlatformError> {
    let mut iov = sys::IoVec {
        iov_base: (regs as *const UserPtRegs as *mut UserPtRegs).cast::<u8>(),
        iov_len: core::mem::size_of::<UserPtRegs>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `regs`; `iov` is valid for the syscall duration.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_PRSTATUS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(PlatformError::Backend)
}

#[inline]
fn get_fp_regs(tid: i32, out: &mut FpState) -> Result<(), PlatformError> {
    let expected_len = core::mem::size_of::<FpState>();
    let mut iov = sys::IoVec {
        iov_base: (out as *mut FpState).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `FpState` (528 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_PRFPREG,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(PlatformError::Backend)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    out._reserved = [0, 0];
    Ok(())
}

#[inline]
fn set_fp_regs(tid: i32, fp: &FpState) -> Result<(), PlatformError> {
    let mut iov = sys::IoVec {
        iov_base: (fp as *const FpState as *mut FpState).cast::<u8>(),
        iov_len: core::mem::size_of::<FpState>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `fp`; `iov` is valid for the syscall duration.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_PRFPREG,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(PlatformError::Backend)
}

#[inline]
fn get_tls_reg(tid: i32) -> Result<u64, PlatformError> {
    let expected_len = core::mem::size_of::<u64>();
    let mut tls: u64 = 0;
    let mut iov = sys::IoVec {
        iov_base: (&mut tls as *mut u64).cast::<u8>(),
        iov_len: expected_len,
    };
    // SAFETY: `iov` points to valid writable `u64` (`tpidr_el0`).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETREGSET,
            tid,
            regset::NT_ARM_TLS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map_err(PlatformError::Backend)?;
    if iov.iov_len != expected_len {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }
    Ok(tls)
}

#[inline]
fn set_tls_reg(tid: i32, tls: u64) -> Result<(), PlatformError> {
    let mut val = tls;
    let mut iov = sys::IoVec {
        iov_base: (&mut val as *mut u64).cast::<u8>(),
        iov_len: core::mem::size_of::<u64>(),
    };
    // SAFETY: `PTRACE_SETREGSET` only reads `val`.
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            regset::NT_ARM_TLS,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(PlatformError::Backend)
}

/// Clear `pt_regs->syscallno = -1` (`NO_SYSCALL`) via `NT_ARM_SYSTEM_CALL`.
///
/// Leaving `syscallno != -1` across the `x7` signal-delivery stop causes Linux
/// arm64 `do_signal()` (`arch/arm64/kernel/signal.c`) to treat the guest's `x0`
/// as a syscall return value: for `-ERESTARTSYS`/`-ERESTARTNOINTR`/`-ERESTARTNOHAND`/
/// `-ERESTART_RESTARTBLOCK` (with ANY `w8 != -1`, including `w8 < -1`), Linux falsely
/// rewinds `pc -= 4`, and for `-ERESTART_RESTARTBLOCK` (`-516`) it also overwrites
/// `x8 = __NR_restart_syscall (128)` when signal delivery is suppressed.
///
/// Setting `NT_ARM_SYSTEM_CALL = -1` clears `in_syscall(regs)` cleanly without
/// modifying `pt_regs->regs[8]` (`x8`), eliminating both bugs at the source.
#[inline]
fn clear_arm_syscallno(tid: i32) -> Result<(), PlatformError> {
    let mut no_syscall: i32 = -1;
    let mut iov = sys::IoVec {
        iov_base: (&mut no_syscall as *mut i32).cast::<u8>(),
        iov_len: core::mem::size_of::<i32>(),
    };
    // SAFETY: `PTRACE_SETREGSET(NT_ARM_SYSTEM_CALL)` reads 4 bytes (`int syscallno`).
    unsafe {
        sys::ptrace(
            sys::PTRACE_SETREGSET,
            tid,
            NT_ARM_SYSTEM_CALL,
            (&mut iov as *mut sys::IoVec) as usize,
        )
    }
    .map(|_| ())
    .map_err(PlatformError::Backend)
}

#[inline]
fn get_siginfo(tid: i32) -> Result<SigInfo, PlatformError> {
    let mut si = SigInfo::default();
    // SAFETY: `SigInfo` matches Linux 64-bit `siginfo_t` (128 bytes).
    unsafe {
        sys::ptrace(
            sys::PTRACE_GETSIGINFO,
            tid,
            0,
            (&mut si as *mut SigInfo) as usize,
        )
    }
    .map_err(PlatformError::Backend)?;
    Ok(si)
}

#[inline]
fn read_all_regs(tid: i32, regs: &mut Regs, fp: &mut FpState) -> Result<(), PlatformError> {
    get_pt_regs(tid, &mut regs.pt)?;
    get_fp_regs(tid, fp)?;
    regs.tpidr_el0 = get_tls_reg(tid)?;
    Ok(())
}

#[inline]
fn write_all_regs(tid: i32, regs: &Regs, fp: &FpState) -> Result<(), PlatformError> {
    set_pt_regs(tid, &regs.pt)?;
    set_fp_regs(tid, fp)?;
    set_tls_reg(tid, regs.tpidr_el0)?;
    Ok(())
}

#[inline]
fn is_restart_errno(x0: u64) -> bool {
    let v = x0 as i32;
    v == -Errno::ERESTARTSYS.raw()
        || v == -Errno::ERESTARTNOINTR.raw()
        || v == -Errno::ERESTARTNOHAND.raw()
        || v == -Errno::ERESTART_RESTARTBLOCK.raw()
}

/// Execute a single real Linux syscall inside a stopped stub thread using its
/// `svc #0; brk #0` instruction pair at `init_regs.pc`, retrying kernel restart codes.
fn inject_syscall(
    tid: i32,
    init_regs: &UserPtRegs,
    nr: usize,
    args: [u64; 6],
) -> Result<usize, i32> {
    loop {
        let mut regs = *init_regs;
        regs.x[8] = nr as u64;
        regs.x[0] = args[0];
        regs.x[1] = args[1];
        regs.x[2] = args[2];
        regs.x[3] = args[3];
        regs.x[4] = args[4];
        regs.x[5] = args[5];

        set_pt_regs(tid, &regs).map_err(platform_err_to_errno)?;

        loop {
            // SAFETY: `tid` is stopped and traced by the current OS thread.
            unsafe { sys::ptrace(sys::PTRACE_CONT, tid, 0, 0) }?;
            let (_, status) = sys::wait4(tid, sys::__WALL | sys::WUNTRACED)?;
            if !sys::wifstopped(status) {
                return Err(Errno::ESRCH.raw());
            }
            let sig = sys::wstopsig(status);
            if sig == SIGTRAP {
                break;
            }
            // Ignore group-stop (`SIGSTOP`) or stray ignorable signals while injecting.
            if sig == SIGSTOP || sig == SIG_KICK || sig == SIG_X7_WORKAROUND {
                continue;
            }
            return Err(Errno::EIO.raw());
        }

        get_pt_regs(tid, &mut regs).map_err(platform_err_to_errno)?;
        match sys::decode_ret(regs.x[0] as isize) {
            Err(e)
                if e == Errno::ERESTARTSYS.raw()
                    || e == Errno::ERESTARTNOINTR.raw()
                    || e == Errno::ERESTARTNOHAND.raw() =>
            {
                continue;
            }
            other => return other,
        }
    }
}

fn platform_err_to_errno(err: PlatformError) -> i32 {
    match err {
        PlatformError::Backend(e) => e,
        PlatformError::OutOfMemory => Errno::ENOMEM.raw(),
        PlatformError::InvalidArgument | PlatformError::InvalidAddress => Errno::EINVAL.raw(),
        PlatformError::Unsupported => Errno::EOPNOTSUPP.raw(),
    }
}

fn errno_to_platform(errno: i32) -> PlatformError {
    if errno == Errno::ENOMEM.raw() {
        PlatformError::OutOfMemory
    } else {
        PlatformError::Backend(errno)
    }
}

/// Kill `stub_pid` and reap it synchronously until it is completely gone.
fn kill_and_reap_stub(stub_pid: i32) {
    let _ = sys::kill(stub_pid, SIGKILL);
    loop {
        match sys::wait4(stub_pid, sys::__WALL) {
            Ok((pid, status)) if pid == stub_pid => {
                if sys::wifexited(status) || sys::wifsignaled(status) {
                    break;
                }
                if sys::wifstopped(status) {
                    // Push SIGKILL through any pending stop.
                    let _ = unsafe { sys::ptrace(sys::PTRACE_CONT, stub_pid, 0, SIGKILL as usize) };
                    continue;
                }
            }
            Ok(_) => break,
            Err(e) if e == Errno::ECHILD.raw() => break,
            Err(_) => break,
        }
    }
}

/// Unmap all non-stub mappings in `stub_pid` so `[0, ARM64_LAYOUT.guest_max_addr)`
/// is 100% empty and only `[stub.start, stub.end())` remains mapped.
fn clear_stub_address_space(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<(), i32> {
    // 1. Clear everything below `stub.start` (covers the entire guest VA space `[0, 0x7f00_0000_0000)`).
    if stub.start > 0 {
        inject_syscall(
            stub_pid,
            init_regs,
            sys::SYS_MUNMAP,
            [0, stub.start as u64, 0, 0, 0, 0],
        )?;
    }

    // 2. Clear everything above `stub.end()` up to 48-bit `TASK_SIZE` (`ARM64_LAYOUT.stub_reserved.end`).
    let upper_start = stub.end() as u64;
    let upper_len = ARM64_LAYOUT.stub_reserved.end.saturating_sub(upper_start);
    if upper_len > 0
        && let Err(e) = inject_syscall(
            stub_pid,
            init_regs,
            sys::SYS_MUNMAP,
            [upper_start, upper_len, 0, 0, 0, 0],
        )
    {
        // Fallback for kernels whose `TASK_SIZE` is smaller than `stub_reserved.end`:
        // read `/proc/<stub_pid>/maps` and unmap every remaining non-stub VMA individually.
        if e == Errno::EINVAL.raw() {
            unmap_remaining_proc_maps(stub_pid, init_regs, stub)?;
        } else {
            return Err(e);
        }
    }
    Ok(())
}

/// Stack-only streaming fallback reader for `/proc/<stub_pid>/maps` (used only on
/// kernels whose `TASK_SIZE` is smaller than `ARM64_LAYOUT.stub_reserved.end`).
/// Uses zero heap allocations and zero TLS so it is safe inside the raw control
/// thread, looping across passes until only the stub mapping remains (never
/// silently truncating at a fixed byte or VMA limit).
fn unmap_remaining_proc_maps(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<(), i32> {
    let mut path_buf = [0u8; 32];
    let path_len = format_proc_maps_path(stub_pid, &mut path_buf);

    for _pass in 0..64 {
        let fd = sys::openat(
            sys::AT_FDCWD,
            &path_buf[..path_len],
            sys::O_RDONLY | sys::O_CLOEXEC,
            0,
        )?;

        let mut ranges = [(0u64, 0u64); 128];
        let mut count = 0usize;
        let mut overflowed = false;

        let mut line_buf = [0u8; 4096];
        let mut carry = 0usize;
        let mut discarding_long_line = false;

        let read_res = (|| -> Result<(), i32> {
            loop {
                let n = sys::read(fd, &mut line_buf[carry..])?;
                if n == 0 {
                    if carry > 0 && !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[..carry],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                    }
                    break;
                }
                let total = carry + n;
                let mut start = 0usize;
                while let Some(rel_nl) = line_buf[start..total].iter().position(|&b| b == b'\n') {
                    let end = start + rel_nl;
                    if !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[start..end],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                    }
                    discarding_long_line = false;
                    start = end + 1;
                }

                let rem = total - start;
                if rem == line_buf.len() {
                    // Single line exceeded 4 KiB (only possible with an ultra-long pathname);
                    // the address prefix is already at the start of `line_buf`, so parse it
                    // once and discard the tail until the next newline.
                    if !discarding_long_line {
                        record_non_stub_vma(
                            &line_buf[..],
                            stub,
                            &mut ranges,
                            &mut count,
                            &mut overflowed,
                        );
                        discarding_long_line = true;
                    }
                    carry = 0;
                } else {
                    if start > 0 && rem > 0 {
                        line_buf.copy_within(start..total, 0);
                    }
                    carry = rem;
                }
            }
            Ok(())
        })();

        let _ = sys::close(fd);
        read_res?;

        if count == 0 {
            return Ok(());
        }
        for &(lo, len) in &ranges[..count] {
            inject_syscall(stub_pid, init_regs, sys::SYS_MUNMAP, [lo, len, 0, 0, 0, 0])?;
        }
        if !overflowed {
            return Ok(());
        }
    }

    Err(Errno::EIO.raw())
}

fn record_non_stub_vma(
    line: &[u8],
    stub: StubPage,
    ranges: &mut [(u64, u64); 128],
    count: &mut usize,
    overflowed: &mut bool,
) {
    let Some(dash) = line.iter().position(|&b| b == b'-') else {
        return;
    };
    let space = line[dash + 1..]
        .iter()
        .position(|&b| b == b' ')
        .map(|p| dash + 1 + p)
        .unwrap_or(line.len());
    let (Some(lo), Some(hi)) = (
        parse_hex_u64(&line[..dash]),
        parse_hex_u64(&line[dash + 1..space]),
    ) else {
        return;
    };
    if lo == stub.start as u64 && hi == stub.end() as u64 {
        return;
    }
    if hi > lo {
        if *count < ranges.len() {
            ranges[*count] = (lo, hi - lo);
            *count += 1;
        } else {
            *overflowed = true;
        }
    }
}

fn format_proc_maps_path(pid: i32, out: &mut [u8; 32]) -> usize {
    let prefix = b"/proc/";
    let suffix = b"/maps\0";
    out[..prefix.len()].copy_from_slice(prefix);
    let mut pos = prefix.len();
    let mut digits = [0u8; 12];
    let mut n = pid.max(0) as u32;
    let mut dlen = 0usize;
    if n == 0 {
        digits[0] = b'0';
        dlen = 1;
    } else {
        while n > 0 {
            digits[dlen] = b'0' + (n % 10) as u8;
            n /= 10;
            dlen += 1;
        }
    }
    for i in (0..dlen).rev() {
        out[pos] = digits[i];
        pos += 1;
    }
    out[pos..pos + suffix.len()].copy_from_slice(suffix);
    pos + suffix.len()
}

fn parse_hex_u64(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut val = 0u64;
    for &b in bytes {
        let d = match b {
            b'0'..=b'9' => (b - b'0') as u64,
            b'a'..=b'f' => (b - b'a' + 10) as u64,
            b'A'..=b'F' => (b - b'A' + 10) as u64,
            _ => return None,
        };
        val = val.checked_mul(16)?.checked_add(d)?;
    }
    Some(val)
}

// ============================================================================
// Raw kernel control thread (owns stub_pid leader with rseq == NULL)
// ============================================================================
//
// Why a raw `clone(CLONE_VM | CLONE_THREAD | ...)` control thread instead of
// `std::thread::spawn`?
//
// On glibc 2.35+, `pthread_create` registers a per-thread `rseq` (restartable
// sequences) area inside glibc's TLS block. On Linux, `clone(CLONE_FILES |
// SIGCHLD)` (without `CLONE_VM`) inherits `current->rseq` into the stub child.
// When the stub later unmaps the inherited warden memory (including glibc's
// TLS page), the kernel's `rseq_handle_notify_resume` faults trying to update
// `rseq->cpu_id` in unmapped memory and kills/stops the stub with
// `SIGSEGV (SI_KERNEL, addr = 0)`.
//
// Spawning the control thread via raw `clone(CLONE_VM | CLONE_THREAD | ...)`
// causes Linux `rseq_fork()` to clear `ctrl_thread->rseq = NULL`. Every stub
// spawned by `ctrl_thread` therefore inherits `rseq == NULL` automatically,
// without needing `GLIBC_TUNABLES` or glibc-version-specific symbols.

const CTRL_GUARD_SIZE: usize = ARM64_LAYOUT.page_size as usize;
const CTRL_STACK_SIZE: usize = 64 * 1024;
const CTRL_MAP_SIZE: usize = CTRL_GUARD_SIZE + CTRL_STACK_SIZE;

const CTRL_STATE_INIT: u32 = 0;
const CTRL_STATE_IDLE: u32 = 1;
const CTRL_STATE_REQ: u32 = 2;
const CTRL_STATE_RESP: u32 = 3;

#[derive(Copy, Clone)]
enum CtrlCmd {
    Map {
        addr: u64,
        len: u64,
        prot: usize,
        flags: usize,
        fd: i32,
        offset: u64,
    },
    Protect {
        addr: u64,
        len: u64,
        prot: usize,
    },
    Unmap {
        addr: u64,
        len: u64,
    },
    CloneExecThread,
    Shutdown,
}

#[derive(Copy, Clone)]
enum CtrlResp {
    Unit(Result<(), PlatformError>),
    Tid(Result<i32, PlatformError>),
}

struct CtrlShared {
    /// Cleared to `0` and futex-woken by Linux on thread exit (`CLONE_CHILD_CLEARTID`).
    ctid: AtomicU32,
    /// Protocol state (`CTRL_STATE_*`), synchronized via `Acquire`/`Release` + futex.
    state: AtomicU32,
    stub: StubPage,
    init_res: UnsafeCell<Result<i32, PlatformError>>,
    cmd: UnsafeCell<CtrlCmd>,
    resp: UnsafeCell<CtrlResp>,
}

// SAFETY: Access to `init_res`, `cmd`, and `resp` is strictly sequenced by
// `Acquire`/`Release` transitions on `state` and caller-side `call_lock`.
unsafe impl Sync for CtrlShared {}

/// Spawn a raw kernel thread via `SYS_CLONE` on `aarch64` (`CONFIG_CLONE_BACKWARDS`:
/// `x0=flags, x1=stack_top, x2=ptid, x3=tls, x4=ctid`).
///
/// The child immediately invokes `entry(arg)` on `stack_top` and MUST exit via
/// `SYS_EXIT` without ever returning.
///
/// # Safety
/// `stack_top` must be 16-byte aligned top of a valid writable stack mapping,
/// `ctid` must point to a valid aligned `AtomicU32` that outlives the thread,
/// and `entry` must never return or access thread-local storage.
#[inline(never)]
unsafe fn clone_raw_ctrl_thread(
    flags: usize,
    stack_top: usize,
    ctid: *mut u32,
    entry: extern "C" fn(*const CtrlShared) -> !,
    arg: *const CtrlShared,
) -> isize {
    let ret: isize;
    unsafe {
        asm!(
            "svc #0",
            "cbnz x0, 2f",
            // Child thread runs on `stack_top` with `current->rseq == NULL`.
            "mov x29, #0",
            "mov x30, #0",
            "mov x0, x10",
            "br x9",
            "2:",
            inlateout("x8") sys::SYS_CLONE => _,
            inlateout("x0") flags as isize => ret,
            in("x1") stack_top,
            in("x2") 0usize,
            in("x3") 0usize, // tls = 0 (with CLONE_SETTLS so ctrl_thread never aliases parent TLS)
            in("x4") ctid as usize,
            in("x9") entry as usize,
            in("x10") arg as usize,
            options(nostack),
        );
    }
    ret
}

struct CtrlHandle {
    stub_pid: i32,
    shared: *mut CtrlShared,
    stack_map_base: usize,
    /// Serializes concurrent callers issuing control commands on the same `AddressSpace`.
    call_lock: Mutex<()>,
    shut_down: AtomicBool,
}

// SAFETY: `CtrlHandle` exclusively owns `shared` and `stack_map_base` until `shutdown`
// waits for the kernel thread to exit (`ctid == 0`) and frees both. All calls
// into `shared` are serialized by `call_lock`.
unsafe impl Send for CtrlHandle {}
unsafe impl Sync for CtrlHandle {}

impl Drop for CtrlHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl CtrlHandle {
    fn spawn(stub: StubPage) -> Result<Self, PlatformError> {
        // Reserve a `PROT_NONE` guard page directly below the 64 KiB control stack.
        // SAFETY: `addr == 0` allocates a fresh anonymous mapping.
        let stack_map_base = unsafe {
            sys::mmap(
                0,
                CTRL_MAP_SIZE,
                PROT_NONE as usize,
                (MAP_PRIVATE | MAP_ANONYMOUS) as usize,
                -1,
                0,
            )
        }
        .map_err(errno_to_platform)?;
        // SAFETY: `[stack_map_base + CTRL_GUARD_SIZE, stack_map_base + CTRL_MAP_SIZE)`
        // lies strictly inside the fresh anonymous mapping we just created.
        if let Err(e) = unsafe {
            sys::mprotect(
                stack_map_base + CTRL_GUARD_SIZE,
                CTRL_STACK_SIZE,
                (PROT_READ | PROT_WRITE) as usize,
            )
        } {
            let _ = unsafe { sys::munmap(stack_map_base, CTRL_MAP_SIZE) };
            return Err(errno_to_platform(e));
        }
        let stack_top = (stack_map_base + CTRL_MAP_SIZE) & !15usize;

        let shared_box = Box::new(CtrlShared {
            ctid: AtomicU32::new(1),
            state: AtomicU32::new(CTRL_STATE_INIT),
            stub,
            init_res: UnsafeCell::new(Err(PlatformError::Backend(Errno::EIO.raw()))),
            cmd: UnsafeCell::new(CtrlCmd::Shutdown),
            resp: UnsafeCell::new(CtrlResp::Unit(Ok(()))),
        });
        let shared_ptr = Box::into_raw(shared_box);

        let flags = sys::CLONE_VM
            | sys::CLONE_FS
            | sys::CLONE_FILES
            | sys::CLONE_SIGHAND
            | sys::CLONE_THREAD
            | sys::CLONE_SETTLS
            | sys::CLONE_CHILD_SETTID
            | sys::CLONE_CHILD_CLEARTID;

        // Block all signals across `clone` so the raw control thread starts with
        // all signals masked from instruction 0 (preventing host signal handlers
        // from ever executing on a thread with `TPIDR_EL0 == 0`), then restore
        // the calling thread's original signal mask immediately afterward.
        let all_masked = !0u64;
        let mut old_mask = 0u64;
        sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask))
            .map_err(errno_to_platform)?;

        // SAFETY: `stack_top` is 16-byte aligned top of `CTRL_STACK_SIZE` RW mapping;
        // `shared_ptr` stays valid until `ctid` drops to 0.
        let raw = unsafe {
            let ctid_ptr = (*shared_ptr).ctid.as_ptr();
            clone_raw_ctrl_thread(flags, stack_top, ctid_ptr, ctrl_thread_entry, shared_ptr)
        };

        let _ = sys::rt_sigprocmask(SIG_SETMASK, Some(&old_mask), None);

        if let Err(e) = sys::decode_ret(raw) {
            // SAFETY: Thread was never created; safe to reclaim immediately.
            unsafe {
                let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                drop(Box::from_raw(shared_ptr));
            }
            return Err(errno_to_platform(e));
        }

        // Wait for `ctrl_thread_entry` to complete `start_stub_leader`.
        // SAFETY: `shared_ptr` is live and valid.
        let shared = unsafe { &*shared_ptr };
        loop {
            let s = shared.state.load(Ordering::Acquire);
            if s != CTRL_STATE_INIT {
                break;
            }
            sys::futex_wait_private(&shared.state, CTRL_STATE_INIT);
        }

        // SAFETY: `ctrl_thread_entry` wrote `init_res` before Release-storing `CTRL_STATE_IDLE`.
        let init_res = unsafe { *shared.init_res.get() };
        match init_res {
            Ok(stub_pid) => Ok(Self {
                stub_pid,
                shared: shared_ptr,
                stack_map_base,
                call_lock: Mutex::new(()),
                shut_down: AtomicBool::new(false),
            }),
            Err(err) => {
                // Thread exits immediately on startup failure; wait for `CLONE_CHILD_CLEARTID`.
                wait_ctrl_thread_exit(shared);
                // SAFETY: Kernel cleared `ctid == 0`; thread is completely gone.
                unsafe {
                    let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                    drop(Box::from_raw(shared_ptr));
                }
                Err(err)
            }
        }
    }

    fn call(&self, cmd: CtrlCmd) -> CtrlResp {
        let _call_guard = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` remains live until `shutdown()` (called in `Drop`).
        let shared = unsafe { &*self.shared };
        // SAFETY: `call_lock` guarantees exclusive caller access while thread is not in `REQ`.
        unsafe { *shared.cmd.get() = cmd };
        shared.state.store(CTRL_STATE_REQ, Ordering::Release);
        sys::futex_wake_private(&shared.state, 1);

        loop {
            let s = shared.state.load(Ordering::Acquire);
            if s == CTRL_STATE_RESP {
                break;
            }
            sys::futex_wait_private(&shared.state, s);
        }

        // SAFETY: Thread wrote `resp` before Release-storing `CTRL_STATE_RESP`.
        let resp = unsafe { *shared.resp.get() };
        shared.state.store(CTRL_STATE_IDLE, Ordering::Release);
        resp
    }

    fn map(
        &self,
        addr: u64,
        len: u64,
        prot: usize,
        flags: usize,
        fd: i32,
        offset: u64,
    ) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Map {
            addr,
            len,
            prot,
            flags,
            fd,
            offset,
        }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    fn protect(&self, addr: u64, len: u64, prot: usize) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Protect { addr, len, prot }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    fn unmap(&self, addr: u64, len: u64) -> Result<(), PlatformError> {
        match self.call(CtrlCmd::Unmap { addr, len }) {
            CtrlResp::Unit(r) => r,
            CtrlResp::Tid(_) => unreachable!(),
        }
    }

    fn clone_exec_thread(&self) -> Result<i32, PlatformError> {
        match self.call(CtrlCmd::CloneExecThread) {
            CtrlResp::Tid(r) => r,
            CtrlResp::Unit(_) => unreachable!(),
        }
    }

    fn shutdown(&self) {
        if self.shut_down.swap(true, Ordering::AcqRel) {
            return;
        }
        let _call_guard = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` is live until we finish waiting for `ctid == 0`.
        let shared = unsafe { &*self.shared };
        unsafe { *shared.cmd.get() = CtrlCmd::Shutdown };
        shared.state.store(CTRL_STATE_REQ, Ordering::Release);
        sys::futex_wake_private(&shared.state, 1);

        wait_ctrl_thread_exit(shared);

        // SAFETY: `ctrl_thread_entry` has exited in the kernel (`ctid == 0`), so
        // neither `stack_map_base` nor `self.shared` can be referenced again.
        unsafe {
            let _ = sys::munmap(self.stack_map_base, CTRL_MAP_SIZE);
            drop(Box::from_raw(self.shared));
        }
    }
}

fn wait_ctrl_thread_exit(shared: &CtrlShared) {
    loop {
        let cur = shared.ctid.load(Ordering::Acquire);
        if cur == 0 {
            break;
        }
        // Must use non-private `FUTEX_WAIT` because Linux's `mm_release` wakes
        // `clear_child_tid` on the shared futex hash bucket.
        sys::futex_wait(&shared.ctid, cur);
    }
}

/// Entry point of the raw kernel control thread.
///
/// Touches ZERO thread-local storage, ZERO heap allocations, and ZERO libc/std
/// synchronization primitives; exits exclusively via raw `SYS_EXIT(0)`.
extern "C" fn ctrl_thread_entry(shared_ptr: *const CtrlShared) -> ! {
    // SAFETY: `shared_ptr` remains valid until this thread exits via `SYS_EXIT`.
    let shared = unsafe { &*shared_ptr };
    let stub = shared.stub;

    let (stub_pid, init_regs) = match start_stub_leader(stub) {
        Ok(pair) => {
            unsafe { *shared.init_res.get() = Ok(pair.0) };
            shared.state.store(CTRL_STATE_IDLE, Ordering::Release);
            sys::futex_wake_private(&shared.state, 1);
            pair
        }
        Err(err) => {
            unsafe { *shared.init_res.get() = Err(err) };
            shared.state.store(CTRL_STATE_IDLE, Ordering::Release);
            sys::futex_wake_private(&shared.state, 1);
            raw_thread_exit();
        }
    };

    loop {
        loop {
            let s = shared.state.load(Ordering::Acquire);
            if s == CTRL_STATE_REQ {
                break;
            }
            sys::futex_wait_private(&shared.state, s);
        }

        // SAFETY: Caller wrote `cmd` before Release-storing `CTRL_STATE_REQ`.
        let cmd = unsafe { *shared.cmd.get() };
        let resp = match cmd {
            CtrlCmd::Map {
                addr,
                len,
                prot,
                flags,
                fd,
                offset,
            } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MMAP,
                    [
                        addr,
                        len,
                        prot as u64,
                        flags as u64,
                        fd as i64 as u64,
                        offset,
                    ],
                )
                .map_err(errno_to_platform)
                .and_then(|mapped| {
                    if mapped as u64 == addr {
                        Ok(())
                    } else {
                        Err(PlatformError::InvalidAddress)
                    }
                });
                CtrlResp::Unit(res)
            }
            CtrlCmd::Protect { addr, len, prot } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MPROTECT,
                    [addr, len, prot as u64, 0, 0, 0],
                )
                .map(|_| ())
                .map_err(errno_to_platform);
                CtrlResp::Unit(res)
            }
            CtrlCmd::Unmap { addr, len } => {
                let res = inject_syscall(
                    stub_pid,
                    &init_regs,
                    sys::SYS_MUNMAP,
                    [addr, len, 0, 0, 0, 0],
                )
                .map(|_| ())
                .map_err(errno_to_platform);
                CtrlResp::Unit(res)
            }
            CtrlCmd::CloneExecThread => {
                let res = clone_exec_thread_in_stub(stub_pid, &init_regs, stub);
                CtrlResp::Tid(res)
            }
            CtrlCmd::Shutdown => break,
        };

        // SAFETY: Caller is waiting for `CTRL_STATE_RESP`.
        unsafe { *shared.resp.get() = resp };
        shared.state.store(CTRL_STATE_RESP, Ordering::Release);
        sys::futex_wake_private(&shared.state, 1);
    }

    kill_and_reap_stub(stub_pid);
    raw_thread_exit();
}

#[inline(never)]
fn raw_thread_exit() -> ! {
    // SAFETY: Terminates only the current kernel thread (`SYS_EXIT`, NOT `SYS_EXIT_GROUP`),
    // triggering `CLONE_CHILD_CLEARTID` to clear `ctid = 0` and futex-wake the waiter.
    unsafe {
        let _ = sys::syscall1(sys::SYS_EXIT, 0);
    }
    loop {
        core::hint::spin_loop();
    }
}

fn start_stub_leader(stub: StubPage) -> Result<(i32, UserPtRegs), PlatformError> {
    let ppid = sys::getpid() as usize;
    // Pass `SIGCHLD` (NEVER `SIGKILL`!) as the clone exit signal so killing a
    // stub can never kill the warden or test harness.
    let flags = sys::CLONE_FILES | (SIGCHLD as usize);

    // SAFETY: `stub.start` points to our RX stub machine code inside `stub_reserved`.
    let raw = unsafe { clone_to_stub(flags, stub.start, ppid) };
    let stub_pid = sys::decode_ret(raw).map_err(errno_to_platform)? as i32;

    let mut already_reaped = false;
    let setup_res = (|| -> Result<UserPtRegs, i32> {
        // 1. Wait for the child's self-sent `SIGSTOP`.
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) {
            if sys::wifexited(status) || sys::wifsignaled(status) {
                already_reaped = true;
            }
            return Err(Errno::EIO.raw());
        }
        if sys::wstopsig(status) != SIGSTOP {
            return Err(Errno::EIO.raw());
        }

        // 2. Attach with `PTRACE_ATTACH` and wait for the attach `SIGSTOP`.
        // SAFETY: `stub_pid` is our stopped child process.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, stub_pid, 0, 0) }?;
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) {
            if sys::wifexited(status) || sys::wifsignaled(status) {
                already_reaped = true;
            }
            return Err(Errno::EIO.raw());
        }
        if sys::wstopsig(status) != SIGSTOP {
            return Err(Errno::EIO.raw());
        }

        // 3. Enable `PTRACE_O_TRACESYSGOOD | PTRACE_O_EXITKILL` on the stub leader.
        // SAFETY: `stub_pid` is attached and stopped in ptrace-stop.
        unsafe {
            sys::ptrace(
                sys::PTRACE_SETOPTIONS,
                stub_pid,
                0,
                sys::PTRACE_O_TRACESYSGOOD | sys::PTRACE_O_EXITKILL,
            )
        }?;

        // 4. Snapshot initial registers and point `pc` at the reusable `svc #0`.
        let mut init_regs = UserPtRegs::default();
        get_pt_regs(stub_pid, &mut init_regs).map_err(platform_err_to_errno)?;
        init_regs.pc = stub.syscall_pc as u64;

        // 5. Unmap all non-stub mappings so `[0, ARM64_LAYOUT.guest_max_addr)` is 100% empty.
        clear_stub_address_space(stub_pid, &init_regs, stub)?;

        Ok(init_regs)
    })();

    match setup_res {
        Ok(init_regs) => Ok((stub_pid, init_regs)),
        Err(e) => {
            if !already_reaped {
                kill_and_reap_stub(stub_pid);
            }
            Err(errno_to_platform(e))
        }
    }
}

fn clone_exec_thread_in_stub(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<i32, PlatformError> {
    let flags = sys::CLONE_VM
        | sys::CLONE_FS
        | sys::CLONE_FILES
        | sys::CLONE_SIGHAND
        | sys::CLONE_THREAD
        | sys::CLONE_PTRACE;
    // Non-zero 16-byte-aligned dummy stack pointer inside `stub_reserved`;
    // the cloned thread stops immediately at `SIGSTOP` before executing any insn.
    let dummy_sp = stub.end() as u64;

    let new_tid = inject_syscall(
        stub_pid,
        init_regs,
        sys::SYS_CLONE,
        [flags as u64, dummy_sp, 0, 0, 0, 0],
    )
    .map_err(errno_to_platform)? as i32;

    // Wait for the `CLONE_PTRACE` initial `SIGSTOP` on `new_tid`.
    let (_, status) =
        sys::wait4(new_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
    if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }

    // Detach while delivering `SIGSTOP` so `new_tid` stays safely in group-stop
    // until an `ExecRunner` OS thread calls `PTRACE_ATTACH`.
    // SAFETY: `new_tid` is stopped in ptrace-stop owned by this thread.
    unsafe { sys::ptrace(sys::PTRACE_DETACH, new_tid, 0, SIGSTOP as usize) }
        .map_err(errno_to_platform)?;

    Ok(new_tid)
}

// ============================================================================
// Cross-thread Vcpu kick coordination
// ============================================================================

struct KickInner {
    pending: bool,
    sent_sig: bool,
    running: Option<(i32, i32)>,
}

struct VcpuKickState {
    inner: Mutex<KickInner>,
}

impl VcpuKickState {
    fn new() -> Self {
        Self {
            inner: Mutex::new(KickInner {
                pending: false,
                sent_sig: false,
                running: None,
            }),
        }
    }

    fn request_kick(&self) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.pending = true;
        if let Some((tgid, tid)) = guard.running
            && !guard.sent_sig
        {
            // Sending `tgkill` while holding `inner` guarantees `Runner` cannot
            // clear `running` and race with an in-flight `tgkill`.
            if sys::tgkill(tgid, tid, SIG_KICK).is_ok() {
                guard.sent_sig = true;
            }
        }
    }

    fn take_pending(&self) -> bool {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        core::mem::replace(&mut guard.pending, false)
    }
}

// ============================================================================
// Execution runner OS thread (owns one cloned exec_tid in stub_pid)
// ============================================================================

type InitPair<T> = Arc<(Mutex<Option<Result<T, PlatformError>>>, Condvar)>;

/// Strategy for handling arm64 `PTRACE_SYSEMU` `x7` clobber + `do_signal()` restart quirks.
#[derive(Copy, Clone, Eq, PartialEq)]
enum SyscallWorkaroundMode {
    /// Production path: unconditionally clear `NT_ARM_SYSTEM_CALL = -1`, trigger the
    /// signal-delivery-stop to recover `x7`, and read regs once afterward.
    UnconditionalClearSyscallno,
    /// Benchmark comparison variant: read `NT_PRSTATUS` at syscall-enter stop and only
    /// clear `NT_ARM_SYSTEM_CALL = -1` when `w8 != -1 && is_restart_errno(x0)`.
    ConditionalClearSyscallno,
    /// Benchmark comparison variant: skip the `x7` workaround entirely (isolates raw
    /// `PTRACE_SYSEMU` baseline cost; does NOT recover `x7`).
    SkipForBench,
}

#[derive(Copy, Clone, Eq, PartialEq)]
enum RunnerPhase {
    Idle,
    RunReq,
    RunDone,
    Shutdown,
}

struct RunnerSlot {
    phase: RunnerPhase,
    regs: Regs,
    fp: FpState,
    kick: Option<Arc<VcpuKickState>>,
    workaround: SyscallWorkaroundMode,
    result: Option<Result<Exit, PlatformError>>,
}

struct RunnerChannel {
    state: Mutex<RunnerSlot>,
    cv_req: Condvar,
    cv_resp: Condvar,
}

struct ExecRunner {
    chan: Arc<RunnerChannel>,
    join: Option<JoinHandle<()>>,
}

impl ExecRunner {
    fn spawn(stub_tgid: i32, exec_tid: i32) -> Result<Self, PlatformError> {
        let chan = Arc::new(RunnerChannel {
            state: Mutex::new(RunnerSlot {
                phase: RunnerPhase::Idle,
                regs: Regs::default(),
                fp: FpState::default(),
                kick: None,
                workaround: SyscallWorkaroundMode::UnconditionalClearSyscallno,
                result: None,
            }),
            cv_req: Condvar::new(),
            cv_resp: Condvar::new(),
        });
        let init_pair: InitPair<()> = Arc::new((Mutex::new(None), Condvar::new()));

        let chan_bg = Arc::clone(&chan);
        let init_bg = Arc::clone(&init_pair);

        let join = thread::Builder::new()
            .name("rvisor-ptrace-exec".to_owned())
            .spawn(move || exec_runner_main(stub_tgid, exec_tid, chan_bg, init_bg))
            .map_err(|e| PlatformError::Backend(e.raw_os_error().unwrap_or(Errno::ENOMEM.raw())))?;

        let (lock, cv) = &*init_pair;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let init_res = loop {
            if let Some(res) = guard.take() {
                break res;
            }
            guard = cv.wait(guard).unwrap_or_else(|e| e.into_inner());
        };
        drop(guard);

        match init_res {
            Ok(()) => Ok(Self {
                chan,
                join: Some(join),
            }),
            Err(err) => {
                let _ = join.join();
                Err(err)
            }
        }
    }

    fn run(
        &mut self,
        regs: &mut Regs,
        fp: &mut FpState,
        kick: Arc<VcpuKickState>,
        workaround: SyscallWorkaroundMode,
    ) -> Result<Exit, PlatformError> {
        let mut slot = self.chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.regs = *regs;
        slot.fp = *fp;
        slot.kick = Some(kick);
        slot.workaround = workaround;
        slot.result = None;
        slot.phase = RunnerPhase::RunReq;
        self.chan.cv_req.notify_one();

        while slot.phase != RunnerPhase::RunDone {
            slot = self
                .chan
                .cv_resp
                .wait(slot)
                .unwrap_or_else(|e| e.into_inner());
        }
        *regs = slot.regs;
        *fp = slot.fp;
        let res = slot.result.take().expect("runner result present");
        slot.phase = RunnerPhase::Idle;
        res
    }

    fn shutdown(mut self) {
        if let Some(handle) = self.join.take() {
            {
                let mut slot = self.chan.state.lock().unwrap_or_else(|e| e.into_inner());
                slot.phase = RunnerPhase::Shutdown;
                self.chan.cv_req.notify_one();
            }
            let _ = handle.join();
        }
    }
}

fn exec_runner_main(
    stub_tgid: i32,
    exec_tid: i32,
    chan: Arc<RunnerChannel>,
    init_pair: InitPair<()>,
) {
    let attach_res = (|| -> Result<(), PlatformError> {
        // SAFETY: `exec_tid` is a stopped thread inside `stub_tgid` detached with `SIGSTOP`.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, exec_tid, 0, 0) }.map_err(errno_to_platform)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
        if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        // Do NOT set `PTRACE_O_EXITKILL` on sibling threads; the leader `stub_pid`
        // already carries `PTRACE_O_EXITKILL` + `PR_SET_PDEATHSIG(SIGKILL)`.
        unsafe {
            sys::ptrace(
                sys::PTRACE_SETOPTIONS,
                exec_tid,
                0,
                sys::PTRACE_O_TRACESYSGOOD,
            )
        }
        .map_err(errno_to_platform)?;
        Ok(())
    })();

    {
        let (lock, cv) = &*init_pair;
        *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(attach_res);
        cv.notify_one();
    }
    if attach_res.is_err() {
        return;
    }

    loop {
        let (mut regs, mut fp, kick, workaround) = {
            let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match slot.phase {
                    RunnerPhase::RunReq => {
                        let regs = slot.regs;
                        let fp = slot.fp;
                        let kick = slot.kick.take().expect("kick state present");
                        let mode = slot.workaround;
                        break (regs, fp, kick, mode);
                    }
                    RunnerPhase::Shutdown => {
                        drop(slot);
                        // Detach cleanly with `SIGSTOP` so no non-leader tracee blocks
                        // `stub_pid` reaping when `CtrlHandle::shutdown` sends `SIGKILL`.
                        if unsafe { sys::ptrace(sys::PTRACE_DETACH, exec_tid, 0, SIGSTOP as usize) }
                            .is_err()
                        {
                            let _ = sys::wait4(exec_tid, sys::__WALL | sys::WNOHANG);
                        }
                        return;
                    }
                    RunnerPhase::Idle | RunnerPhase::RunDone => {
                        slot = chan.cv_req.wait(slot).unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
        };

        let res = run_guest_once(stub_tgid, exec_tid, &mut regs, &mut fp, &kick, workaround);

        let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.regs = regs;
        slot.fp = fp;
        slot.result = Some(res);
        slot.phase = RunnerPhase::RunDone;
        chan.cv_resp.notify_one();
    }
}

fn drain_pending_signal(exec_tid: i32, expected_sig: i32) -> Result<(), PlatformError> {
    loop {
        // SAFETY: `exec_tid` is stopped in ptrace-stop owned by this thread.
        unsafe { sys::ptrace(sys::PTRACE_SYSEMU, exec_tid, 0, 0) }.map_err(errno_to_platform)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform)?;
        if !sys::wifstopped(status) {
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }
        let sig = sys::wstopsig(status);
        if sig == expected_sig {
            return Ok(());
        }
        if sig == (SIGTRAP | SYSCALL_STOP_BIT) {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        // Any other stop (e.g. sibling `SIGSTOP` group-stop or unrelated async signal):
        // suppress and keep looping until `expected_sig` is consumed so it cannot leak
        // into the next `Platform::run`.
    }
}

fn run_guest_once(
    stub_tgid: i32,
    exec_tid: i32,
    regs: &mut Regs,
    fp: &mut FpState,
    kick: &VcpuKickState,
    workaround: SyscallWorkaroundMode,
) -> Result<Exit, PlatformError> {
    // Load guest general, FP/SIMD, and TLS registers before arming kick delivery.
    write_all_regs(exec_tid, regs, fp)?;

    // Arm kick tracking atomically. If a kick arrived before we enter
    // `PTRACE_SYSEMU`, consume it immediately without executing guest code.
    {
        let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending {
            guard.pending = false;
            return Ok(Exit::Kicked);
        }
        guard.running = Some((stub_tgid, exec_tid));
        guard.sent_sig = false;
    }

    let (stop_sig, kicked_by_sig, extra_kick_pending) = loop {
        // SAFETY: `exec_tid` is stopped in ptrace-stop owned by this thread.
        if let Err(e) = unsafe { sys::ptrace(sys::PTRACE_SYSEMU, exec_tid, 0, 0) } {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            return Err(errno_to_platform(e));
        }

        let (_, status) = match sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED) {
            Ok(v) => v,
            Err(e) => {
                let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.running = None;
                guard.sent_sig = false;
                return Err(errno_to_platform(e));
            }
        };

        if !sys::wifstopped(status) {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let sig = sys::wstopsig(status);
        if sig == SIGSTOP {
            // Group-stop initiated by sibling thread attach/detach; ignore and resume.
            continue;
        }

        if sig == SIG_KICK {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            if guard.sent_sig {
                guard.running = None;
                guard.sent_sig = false;
                guard.pending = false;
                break (sig, true, false);
            }
            // Stray `SIGCHLD` not sent by `kick()`; ignore and keep running.
            continue;
        }

        let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.running = None;
        let was_sent = core::mem::replace(&mut guard.sent_sig, false);
        break (sig, false, was_sent);
    };

    if kicked_by_sig {
        read_all_regs(exec_tid, regs, fp)?;
        return Ok(Exit::Kicked);
    }

    if stop_sig == (SIGTRAP | SYSCALL_STOP_BIT) {
        match workaround {
            SyscallWorkaroundMode::UnconditionalClearSyscallno => {
                // Clear `pt_regs->syscallno = -1` (`NO_SYSCALL`) BEFORE triggering
                // the `x7` signal-delivery-stop so Linux `do_signal()` never falsely
                // rewinds `pc` (even for `w8 < -1`) and never clobbers `x8 = 128`
                // on `-ERESTART_RESTARTBLOCK` (`-516`), without modifying `x8`.
                clear_arm_syscallno(exec_tid)?;
                let expected_sig = if extra_kick_pending {
                    SIG_KICK
                } else {
                    sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND)
                        .map_err(errno_to_platform)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_all_regs(exec_tid, regs, fp)?;
            }
            SyscallWorkaroundMode::ConditionalClearSyscallno => {
                // Benchmark comparison variant: inspect `x0`/`x8` at the syscall stop
                // and only clear `NT_ARM_SYSTEM_CALL = -1` when `do_signal()` would
                // trigger restart handling (`w8 != -1 && is_restart_errno(x0)`).
                let mut pre_pt = UserPtRegs::default();
                get_pt_regs(exec_tid, &mut pre_pt)?;
                if (pre_pt.x[8] as i32) != -1 && is_restart_errno(pre_pt.x[0]) {
                    clear_arm_syscallno(exec_tid)?;
                }
                let expected_sig = if extra_kick_pending {
                    SIG_KICK
                } else {
                    sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND)
                        .map_err(errno_to_platform)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_all_regs(exec_tid, regs, fp)?;
            }
            SyscallWorkaroundMode::SkipForBench => {
                read_all_regs(exec_tid, regs, fp)?;
                if extra_kick_pending {
                    drain_pending_signal(exec_tid, SIG_KICK)?;
                }
            }
        }
        regs.save_orig_x0();
        return Ok(Exit::Syscall);
    }

    // Synchronous fault or trap: read `siginfo_t` and registers BEFORE draining
    // any concurrent `SIG_KICK` so `siginfo` is not overwritten.
    let siginfo = get_siginfo(exec_tid)?;
    read_all_regs(exec_tid, regs, fp)?;
    if extra_kick_pending {
        drain_pending_signal(exec_tid, SIG_KICK)?;
    }

    Ok(classify_stop_signal(stop_sig, &siginfo))
}

fn classify_stop_signal(stop_sig: i32, siginfo: &SigInfo) -> Exit {
    // Only address/protection faults (`SIGSEGV` + `SEGV_MAPERR`/`SEGV_ACCERR`) produce
    // `Exit::Fault`. Non-page-fault `SIGSEGV` (`SI_USER`, `SI_KERNEL`, MTE, etc.) and every
    // `SIGBUS` (`BUS_ADRERR` past the end of a device or a shrunk file, `BUS_ADRALN`
    // alignment faults, etc.) are reported as `Exit::Signal`, matching `ptrace/x86_64.rs`
    // and both systrap backends.
    if stop_sig == SIGSEGV && (siginfo.code == SEGV_MAPERR || siginfo.code == SEGV_ACCERR) {
        return Exit::Fault {
            addr: siginfo.addr(),
            access: Access::UNKNOWN,
        };
    }

    Exit::Signal(SignalInfo {
        signo: siginfo.signo,
        code: siginfo.code,
        addr: siginfo.addr(),
    })
}

// ============================================================================
// Public Platform types
// ============================================================================

struct PtraceVcpuState {
    kick: Arc<VcpuKickState>,
    fp: Mutex<FpState>,
}

/// Arm64 Linux `ptrace` [`Platform`] backend.
pub struct PtracePlatform {
    registry: Arc<BackingRegistry>,
    stub: StubPage,
    next_space_id: AtomicU64,
    spaces: RwLock<HashMap<SpaceId, Arc<PtraceAddressSpace>>>,
    vcpus: RwLock<HashMap<VcpuId, Arc<PtraceVcpuState>>>,
}

impl PtracePlatform {
    /// Create a new arm64 [`PtracePlatform`] wired to the global [`BackingRegistry`].
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new arm64 [`PtracePlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        // `ptrace` maps guest pages directly into host stub `mmap`s, so 4 KiB
        // `ARM64_LAYOUT` mappings require a 4 KiB host page size.
        if sys::host_page_size() != ARM64_LAYOUT.page_size as usize {
            return Err(PlatformError::Unsupported);
        }
        let stub = ensure_stub_page()?;
        Ok(Self {
            registry,
            stub,
            next_space_id: AtomicU64::new(1),
            spaces: RwLock::new(HashMap::new()),
            vcpus: RwLock::new(HashMap::new()),
        })
    }

    /// Return the [`BackingRegistry`] associated with this platform.
    pub fn registry(&self) -> Arc<BackingRegistry> {
        Arc::clone(&self.registry)
    }

    /// Return the fixed virtual address of the stub code page (inside `ARM64_LAYOUT.stub_reserved`).
    pub fn stub_page_addr(&self) -> u64 {
        self.stub.start as u64
    }

    /// Return the host PID of the stub process backing `space`, if live.
    pub fn stub_pid(&self, space: SpaceId) -> Option<i32> {
        self.spaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&space)
            .map(|s| s.ctrl.stub_pid)
    }

    /// Internal measurement helper for benchmarking raw `PTRACE_SYSEMU` without
    /// the arm64 `x7` workaround to isolate workaround overhead.
    #[doc(hidden)]
    pub fn run_without_x7_workaround_for_bench(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(vcpu, space, regs, SyscallWorkaroundMode::SkipForBench)
    }

    /// Internal measurement helper comparing conditional `NT_ARM_SYSTEM_CALL = -1`
    /// (extra `PTRACE_GETREGSET` pre-check) vs the production unconditional path.
    #[doc(hidden)]
    pub fn run_with_conditional_syscallno_clear_for_bench(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(
            vcpu,
            space,
            regs,
            SyscallWorkaroundMode::ConditionalClearSyscallno,
        )
    }

    fn get_space(&self, space: SpaceId) -> Result<Arc<PtraceAddressSpace>, PlatformError> {
        self.spaces
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&space)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn get_vcpu(&self, vcpu: VcpuId) -> Result<Arc<PtraceVcpuState>, PlatformError> {
        self.vcpus
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&vcpu)
            .cloned()
            .ok_or(PlatformError::InvalidArgument)
    }

    fn run_inner(
        &self,
        vcpu: VcpuId,
        space: SpaceId,
        regs: &mut Regs,
        workaround: SyscallWorkaroundMode,
    ) -> Result<Exit, PlatformError> {
        let vcpu_state = self.get_vcpu(vcpu)?;
        let space_arc = self.get_space(space)?;
        if vcpu_state.kick.take_pending() {
            return Ok(Exit::Kicked);
        }
        let mut fp = *vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
        let mut checkout = space_arc.checkout_runner()?;
        let res =
            checkout
                .runner_mut()
                .run(regs, &mut fp, Arc::clone(&vcpu_state.kick), workaround);
        if res.is_ok() {
            *vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner()) = fp;
        }
        res
    }
}

/// Guest address space backed by a dedicated Linux stub process (`mm_struct`).
struct PtraceAddressSpace {
    ctrl: CtrlHandle,
    idle_runners: Mutex<Vec<ExecRunner>>,
}

impl PtraceAddressSpace {
    fn checkout_runner(&self) -> Result<RunnerCheckout<'_>, PlatformError> {
        let existing = {
            let mut guard = self.idle_runners.lock().unwrap_or_else(|e| e.into_inner());
            guard.pop()
        };
        let runner = match existing {
            Some(r) => r,
            None => {
                let exec_tid = self.ctrl.clone_exec_thread()?;
                ExecRunner::spawn(self.ctrl.stub_pid, exec_tid)?
            }
        };
        Ok(RunnerCheckout {
            space: self,
            runner: Some(runner),
        })
    }
}

impl Drop for PtraceAddressSpace {
    fn drop(&mut self) {
        let runners = {
            let mut guard = self.idle_runners.lock().unwrap_or_else(|e| e.into_inner());
            core::mem::take(&mut *guard)
        };
        for runner in runners {
            runner.shutdown();
        }
        self.ctrl.shutdown();
    }
}

struct RunnerCheckout<'a> {
    space: &'a PtraceAddressSpace,
    runner: Option<ExecRunner>,
}

impl RunnerCheckout<'_> {
    fn runner_mut(&mut self) -> &mut ExecRunner {
        self.runner
            .as_mut()
            .expect("runner present while checked out")
    }
}

impl Drop for RunnerCheckout<'_> {
    fn drop(&mut self) {
        if let Some(runner) = self.runner.take() {
            self.space
                .idle_runners
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(runner);
        }
    }
}

impl Platform for PtracePlatform {
    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
            device_mapping: true,
            vcpu_thread_movable: true,
            fp_state: Arm64::DEFAULT_FP_LAYOUT,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<SpaceId, PlatformError> {
        let ctrl = CtrlHandle::spawn(self.stub)?;
        let id = SpaceId(self.next_space_id.fetch_add(1, Ordering::Relaxed));
        self.spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                id,
                Arc::new(PtraceAddressSpace {
                    ctrl,
                    idle_runners: Mutex::new(Vec::new()),
                }),
            );
        Ok(id)
    }

    fn destroy_address_space(&self, space: SpaceId) -> Result<(), PlatformError> {
        let removed = self
            .spaces
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&space)
            .ok_or(PlatformError::InvalidArgument)?;
        drop(removed);
        Ok(())
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<VcpuId, PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        map.insert(
            cfg.id,
            Arc::new(PtraceVcpuState {
                kick: Arc::new(VcpuKickState::new()),
                fp: Mutex::new(FpState::default()),
            }),
        );
        Ok(cfg.id)
    }

    fn destroy_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        self.vcpus
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&vcpu)
            .ok_or(PlatformError::InvalidArgument)?;
        Ok(())
    }

    fn map(
        &self,
        space: SpaceId,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let resolved = match src {
            MapSource::Device(dev) => resolve_device_range(&self.registry, &ARM64_LAYOUT, at, dev)?,
            src => resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?,
        };
        let linux_prot = prot_to_linux(prot);
        space.ctrl.map(
            at.start,
            at.len,
            linux_prot,
            resolved.flags,
            resolved.fd,
            resolved.file_offset,
        )
    }

    fn protect(&self, space: SpaceId, at: GuestRange, prot: Prot) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.protect(at.start, at.len, prot_to_linux(prot))
    }

    fn unmap(&self, space: SpaceId, at: GuestRange) -> Result<(), PlatformError> {
        let space = self.get_space(space)?;
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.unmap(at.start, at.len)
    }

    fn run(&self, vcpu: VcpuId, space: SpaceId, regs: &mut Regs) -> Result<Exit, PlatformError> {
        self.run_inner(
            vcpu,
            space,
            regs,
            SyscallWorkaroundMode::UnconditionalClearSyscallno,
        )
    }

    fn get_fp_state(&self, vcpu: VcpuId, out: &mut [u8]) -> Result<(), PlatformError> {
        if out.len() < FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let state = self.get_vcpu(vcpu)?;
        let fp = *state.fp.lock().unwrap_or_else(|e| e.into_inner());
        out[..FpState::SIZE].copy_from_slice(&fp.to_le_bytes());
        Ok(())
    }

    fn set_fp_state(&self, vcpu: VcpuId, data: &[u8]) -> Result<(), PlatformError> {
        if data.len() < FpState::SIZE {
            return Err(PlatformError::InvalidArgument);
        }
        let state = self.get_vcpu(vcpu)?;
        let bytes: &[u8; FpState::SIZE] = data[..FpState::SIZE]
            .try_into()
            .map_err(|_| PlatformError::InvalidArgument)?;
        let fp = FpState::from_le_bytes(bytes);
        *state.fp.lock().unwrap_or_else(|e| e.into_inner()) = fp;
        Ok(())
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = self.get_vcpu(vcpu)?;
        state.kick.request_kick();
        Ok(())
    }

    fn set_dirty_tracking(&self, _enabled: bool) -> Result<(), PlatformError> {
        Err(PlatformError::Unsupported)
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rvisor_kernel_abi::signal::{BUS_ADRALN, BUS_ADRERR, SI_KERNEL, SI_USER, SIGBUS};

    #[test]
    fn classify_stop_signal_restricts_exit_fault_to_page_fault_segv_codes() {
        let addr = 0x0000_0000_1234_5678u64;

        for code in [SEGV_MAPERR, SEGV_ACCERR] {
            let info = SigInfo::fault(SIGSEGV, code, addr);
            assert_eq!(
                classify_stop_signal(SIGSEGV, &info),
                Exit::Fault {
                    addr,
                    access: Access::UNKNOWN,
                },
                "SIGSEGV with si_code={code} must map to Exit::Fault"
            );
        }

        for code in [SI_USER, SI_KERNEL, 9 /* SEGV_MTESERR */] {
            let info = SigInfo::fault(SIGSEGV, code, addr);
            assert_eq!(
                classify_stop_signal(SIGSEGV, &info),
                Exit::Signal(SignalInfo {
                    signo: SIGSEGV,
                    code,
                    addr,
                }),
                "non-page-fault SIGSEGV with si_code={code} must map to Exit::Signal"
            );
        }

        for code in [BUS_ADRERR, BUS_ADRALN] {
            let info = SigInfo::fault(SIGBUS, code, addr);
            assert_eq!(
                classify_stop_signal(SIGBUS, &info),
                Exit::Signal(SignalInfo {
                    signo: SIGBUS,
                    code,
                    addr,
                }),
                "SIGBUS with si_code={code} must map to Exit::Signal"
            );
        }
    }
}
