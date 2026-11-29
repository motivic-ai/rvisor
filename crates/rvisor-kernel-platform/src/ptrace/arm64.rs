//! Linux `aarch64` `ptrace` [`Platform`] backend.
//!
//! Each [`PtraceAddressSpace`] owns a dedicated stub process whose single code
//! page lives strictly inside [`ARM64_LAYOUT.stub_reserved`](rvisor_kernel_arch::arm64::ARM64_LAYOUT).
//!
//! ## Tracer thread ownership & `Send + Sync` soundness
//!
//! Linux `ptrace` binds every tracee strictly to the OS thread that attached to
//! it, and `PTRACE_O_EXITKILL` kills the tracee if that tracer OS thread exits.
//! Because `Platform::AddressSpace: Send + Sync` and `Platform::Vcpu: Send`
//! allow callers to move vCPUs across arbitrary Rust threads (including
//! short-lived `std::thread::scope` workers) and drop address spaces from any
//! thread:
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
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::mm::{
    MAP_ANONYMOUS, MAP_FIXED_NOREPLACE, MAP_PRIVATE, PROT_EXEC, PROT_READ, PROT_WRITE,
};
use rvisor_kernel_abi::signal::{
    SIGBUS, SIGCHLD, SIGKILL, SIGSEGV, SIGSTOP, SIGTRAP, SIGURG, SigInfo,
};
use rvisor_kernel_arch::arm64::{ARM64_LAYOUT, FpState, SYSCALL_INSN_LEN, UserPtRegs, regset};
use rvisor_kernel_arch::{AddressSpaceLayout, ArchKind, Regs};
use rvisor_kernel_core::{
    Access, DirtyFrames, Exit, GuestRange, MapSource, Platform, PlatformCaps, PlatformError, Prot,
    SignalInfo, VcpuConfig, VcpuId,
};

use crate::host::BackingRegistry;
use crate::sys;

use super::{prot_to_linux, resolve_map_source, validate_guest_range};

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
            in("x8") sys::SYS_CLONE,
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
    let mut iov = sys::IoVec {
        iov_base: (out as *mut UserPtRegs).cast::<u8>(),
        iov_len: core::mem::size_of::<UserPtRegs>(),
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
    .map(|_| ())
    .map_err(PlatformError::Backend)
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
    let mut iov = sys::IoVec {
        iov_base: (out as *mut FpState).cast::<u8>(),
        iov_len: core::mem::size_of::<FpState>(),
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
    let mut tls: u64 = 0;
    let mut iov = sys::IoVec {
        iov_base: (&mut tls as *mut u64).cast::<u8>(),
        iov_len: core::mem::size_of::<u64>(),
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
fn read_all_regs(tid: i32, regs: &mut Regs) -> Result<(), PlatformError> {
    get_pt_regs(tid, &mut regs.general.pt)?;
    get_fp_regs(tid, &mut regs.fp)?;
    regs.general.tpidr_el0 = get_tls_reg(tid)?;
    Ok(())
}

#[inline]
fn write_all_regs(tid: i32, regs: &Regs) -> Result<(), PlatformError> {
    set_pt_regs(tid, &regs.general.pt)?;
    set_fp_regs(tid, &regs.fp)?;
    set_tls_reg(tid, regs.general.tpidr_el0)?;
    Ok(())
}

/// Undo the Linux arm64 false PC rewind in `arch_do_signal_or_restart`.
///
/// When resuming from a `PTRACE_SYSEMU` syscall-enter stop to catch the `x7`
/// workaround signal-delivery-stop, the kernel sees `in_syscall(regs)` (`int32(x8) >= 0`)
/// and inspects `int32(x0)` as if it were a syscall return value. If the guest's
/// first syscall argument happens to match `-ERESTARTSYS` (-512), `-ERESTARTNOINTR`
/// (-513), `-ERESTARTNOHAND` (-514), or `-ERESTART_RESTARTBLOCK` (-516), Linux
/// rewinds `pc` by 4 bytes before stopping for signal delivery. Advance `pc` back
/// by 4 so `pc` stays immediately after `svc #0`.
#[inline]
fn undo_arm64_false_pc_rewind(pt: &mut UserPtRegs) {
    if (pt.x[8] as i32) >= 0 {
        match pt.x[0] as i32 {
            x if x == -Errno::ERESTARTSYS.raw()
                || x == -Errno::ERESTARTNOINTR.raw()
                || x == -Errno::ERESTARTNOHAND.raw()
                || x == -Errno::ERESTART_RESTARTBLOCK.raw() =>
            {
                pt.pc = pt.pc.wrapping_add(SYSCALL_INSN_LEN);
            }
            _ => {}
        }
    }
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

fn unmap_remaining_proc_maps(
    stub_pid: i32,
    init_regs: &UserPtRegs,
    stub: StubPage,
) -> Result<(), i32> {
    let text = std::fs::read_to_string(format!("/proc/{stub_pid}/maps"))
        .map_err(|e| e.raw_os_error().unwrap_or(Errno::EIO.raw()))?;
    let mut ranges: Vec<(u64, u64)> = Vec::new();
    for line in text.lines() {
        let Some(addr_part) = line.split_whitespace().next() else {
            continue;
        };
        let Some((lo_s, hi_s)) = addr_part.split_once('-') else {
            continue;
        };
        let (Ok(lo), Ok(hi)) = (u64::from_str_radix(lo_s, 16), u64::from_str_radix(hi_s, 16))
        else {
            continue;
        };
        if lo == stub.start as u64 && hi == stub.end() as u64 {
            continue;
        }
        if hi > lo {
            ranges.push((lo, hi - lo));
        }
    }
    for (lo, len) in ranges {
        inject_syscall(stub_pid, init_regs, sys::SYS_MUNMAP, [lo, len, 0, 0, 0, 0])?;
    }
    Ok(())
}

// ============================================================================
// Control thread (owns stub_pid leader)
// ============================================================================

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

enum CtrlResp {
    Unit(Result<(), PlatformError>),
    Tid(Result<i32, PlatformError>),
}

struct CtrlSlot {
    cmd: Option<CtrlCmd>,
    resp: Option<CtrlResp>,
}

struct CtrlChannel {
    state: Mutex<CtrlSlot>,
    cv_req: Condvar,
    cv_resp: Condvar,
}

struct CtrlHandle {
    stub_pid: i32,
    chan: Arc<CtrlChannel>,
    /// Serializes concurrent callers issuing control commands on the same `AddressSpace`.
    call_lock: Mutex<()>,
    join: Mutex<Option<JoinHandle<()>>>,
}

impl CtrlHandle {
    fn spawn(stub: StubPage) -> Result<Self, PlatformError> {
        let chan = Arc::new(CtrlChannel {
            state: Mutex::new(CtrlSlot {
                cmd: None,
                resp: None,
            }),
            cv_req: Condvar::new(),
            cv_resp: Condvar::new(),
        });
        let init_pair = Arc::new((
            Mutex::new(None::<Result<i32, PlatformError>>),
            Condvar::new(),
        ));

        let chan_bg = Arc::clone(&chan);
        let init_bg = Arc::clone(&init_pair);

        let join = thread::Builder::new()
            .name("rvisor-ptrace-ctrl".to_owned())
            .spawn(move || ctrl_thread_main(stub, chan_bg, init_bg))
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
            Ok(stub_pid) => Ok(Self {
                stub_pid,
                chan,
                call_lock: Mutex::new(()),
                join: Mutex::new(Some(join)),
            }),
            Err(err) => {
                let _ = join.join();
                Err(err)
            }
        }
    }

    fn call(&self, cmd: CtrlCmd) -> CtrlResp {
        let _call_guard = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut slot = self.chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.cmd = Some(cmd);
        self.chan.cv_req.notify_one();
        loop {
            if let Some(resp) = slot.resp.take() {
                return resp;
            }
            slot = self
                .chan
                .cv_resp
                .wait(slot)
                .unwrap_or_else(|e| e.into_inner());
        }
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
        let handle = self.join.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(handle) = handle {
            {
                let mut slot = self.chan.state.lock().unwrap_or_else(|e| e.into_inner());
                slot.cmd = Some(CtrlCmd::Shutdown);
                self.chan.cv_req.notify_one();
            }
            let _ = handle.join();
        }
    }
}

type InitPair<T> = Arc<(Mutex<Option<Result<T, PlatformError>>>, Condvar)>;

fn ctrl_thread_main(stub: StubPage, chan: Arc<CtrlChannel>, init_pair: InitPair<i32>) {
    let startup = start_stub_leader(stub);
    let (stub_pid, init_regs) = match startup {
        Ok(pair) => {
            let (lock, cv) = &*init_pair;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Ok(pair.0));
            cv.notify_one();
            pair
        }
        Err(err) => {
            let (lock, cv) = &*init_pair;
            *lock.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(err));
            cv.notify_one();
            return;
        }
    };

    loop {
        let cmd = {
            let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(c) = slot.cmd.take() {
                    break c;
                }
                slot = chan.cv_req.wait(slot).unwrap_or_else(|e| e.into_inner());
            }
        };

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

        let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.resp = Some(resp);
        chan.cv_resp.notify_one();
    }

    kill_and_reap_stub(stub_pid);
}

fn start_stub_leader(stub: StubPage) -> Result<(i32, UserPtRegs), PlatformError> {
    let ppid = sys::getpid() as usize;
    // Pass `SIGCHLD` (NEVER `SIGKILL`!) as the clone exit signal so killing a
    // stub can never kill the warden or test harness.
    let flags = sys::CLONE_FILES | (SIGCHLD as usize);

    // SAFETY: `stub.start` points to our RX stub machine code inside `stub_reserved`.
    let raw = unsafe { clone_to_stub(flags, stub.start, ppid) };
    let stub_pid = sys::decode_ret(raw).map_err(errno_to_platform)? as i32;

    let setup_res = (|| -> Result<UserPtRegs, i32> {
        // 1. Wait for the child's self-sent `SIGSTOP`.
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
            return Err(Errno::EIO.raw());
        }

        // 2. Attach with `PTRACE_ATTACH` and wait for the attach `SIGSTOP`.
        // SAFETY: `stub_pid` is our stopped child process.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, stub_pid, 0, 0) }?;
        let (_, status) = sys::wait4(stub_pid, sys::__WALL | sys::WUNTRACED)?;
        if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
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
            kill_and_reap_stub(stub_pid);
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
    kick: Option<Arc<VcpuKickState>>,
    skip_x7_workaround: bool,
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
                kick: None,
                skip_x7_workaround: false,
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
        kick: Arc<VcpuKickState>,
        skip_x7_workaround: bool,
    ) -> Result<Exit, PlatformError> {
        let mut slot = self.chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.regs = *regs;
        slot.kick = Some(kick);
        slot.skip_x7_workaround = skip_x7_workaround;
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
        let (mut regs, kick, skip_x7_workaround) = {
            let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                match slot.phase {
                    RunnerPhase::RunReq => {
                        let regs = slot.regs;
                        let kick = slot.kick.take().expect("kick state present");
                        let skip = slot.skip_x7_workaround;
                        break (regs, kick, skip);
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

        let res = run_guest_once(stub_tgid, exec_tid, &mut regs, &kick, skip_x7_workaround);

        let mut slot = chan.state.lock().unwrap_or_else(|e| e.into_inner());
        slot.regs = regs;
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
        if sig == SIGSTOP {
            continue;
        }
        if sig == expected_sig {
            return Ok(());
        }
        if sig == (SIGTRAP | SYSCALL_STOP_BIT) {
            return Err(PlatformError::Backend(Errno::EIO.raw()));
        }
        return Ok(());
    }
}

fn run_guest_once(
    stub_tgid: i32,
    exec_tid: i32,
    regs: &mut Regs,
    kick: &VcpuKickState,
    skip_x7_workaround: bool,
) -> Result<Exit, PlatformError> {
    // Load guest general, FP/SIMD, and TLS registers before arming kick delivery.
    write_all_regs(exec_tid, regs)?;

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
        read_all_regs(exec_tid, regs)?;
        return Ok(Exit::Kicked);
    }

    if stop_sig == (SIGTRAP | SYSCALL_STOP_BIT) {
        if !skip_x7_workaround {
            // ARM64 `PTRACE_SYSEMU` Quirk 1 (`x7` clobber):
            // At a syscall-enter stop (`SIGTRAP | 0x80`), Linux overwrites `x[7]`
            // with `0` in `tracehook_report_syscall`. Queue a benign signal and
            // resume with `PTRACE_SYSEMU` so the kernel restores the true `x7`,
            // skips syscall execution, and stops at signal-delivery-stop before
            // the next guest instruction.
            //
            // If a concurrent `kick()` already queued `SIG_KICK`, reuse that
            // signal to trigger the stop and drain it simultaneously.
            let expected_sig = if extra_kick_pending {
                SIG_KICK
            } else {
                sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND).map_err(errno_to_platform)?;
                SIG_X7_WORKAROUND
            };
            drain_pending_signal(exec_tid, expected_sig)?;
            read_all_regs(exec_tid, regs)?;

            // ARM64 `PTRACE_SYSEMU` Quirk 2 (false PC rewind):
            // Undo `arch_do_signal_or_restart`'s `-4` rewind when `int32(x8) >= 0`
            // and `int32(x0)` matches a Linux kernel restart code.
            undo_arm64_false_pc_rewind(&mut regs.general.pt);
        } else {
            read_all_regs(exec_tid, regs)?;
            if extra_kick_pending {
                drain_pending_signal(exec_tid, SIG_KICK)?;
            }
        }
        regs.save_orig_x0();
        return Ok(Exit::Syscall);
    }

    // Synchronous fault or trap: read `siginfo_t` and registers BEFORE draining
    // any concurrent `SIG_KICK` so `siginfo` is not overwritten.
    let siginfo = get_siginfo(exec_tid)?;
    read_all_regs(exec_tid, regs)?;
    if extra_kick_pending {
        drain_pending_signal(exec_tid, SIG_KICK)?;
    }

    if stop_sig == SIGSEGV || stop_sig == SIGBUS {
        return Ok(Exit::Fault {
            addr: siginfo.addr(),
            access: Access::UNKNOWN,
        });
    }

    Ok(Exit::Signal(SignalInfo {
        signo: siginfo.signo,
        code: siginfo.code,
        addr: siginfo.addr(),
    }))
}

// ============================================================================
// Public Platform types
// ============================================================================

/// Arm64 Linux `ptrace` [`Platform`] backend.
pub struct PtracePlatform {
    registry: Arc<BackingRegistry>,
    stub: StubPage,
    vcpus: Arc<RwLock<HashMap<VcpuId, Arc<VcpuKickState>>>>,
}

impl PtracePlatform {
    /// Create a new arm64 [`PtracePlatform`] wired to the global [`BackingRegistry`].
    pub fn new() -> Result<Self, PlatformError> {
        Self::with_registry(BackingRegistry::global())
    }

    /// Create a new arm64 [`PtracePlatform`] using a specific [`BackingRegistry`].
    pub fn with_registry(registry: Arc<BackingRegistry>) -> Result<Self, PlatformError> {
        let stub = ensure_stub_page()?;
        Ok(Self {
            registry,
            stub,
            vcpus: Arc::new(RwLock::new(HashMap::new())),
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

    /// Internal measurement helper for benchmarking raw `PTRACE_SYSEMU` without
    /// the arm64 `x7` workaround to isolate workaround overhead.
    #[doc(hidden)]
    pub fn run_without_x7_workaround_for_bench(
        &self,
        vcpu: &mut PtraceVcpu,
        space: &PtraceAddressSpace,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(vcpu, space, regs, true)
    }

    fn run_inner(
        &self,
        vcpu: &mut PtraceVcpu,
        space: &PtraceAddressSpace,
        regs: &mut Regs,
        skip_x7_workaround: bool,
    ) -> Result<Exit, PlatformError> {
        if vcpu.kick.take_pending() {
            return Ok(Exit::Kicked);
        }
        let mut checkout = space.checkout_runner()?;
        checkout
            .runner_mut()
            .run(regs, Arc::clone(&vcpu.kick), skip_x7_workaround)
    }
}

/// Guest address space backed by a dedicated Linux stub process (`mm_struct`).
pub struct PtraceAddressSpace {
    ctrl: CtrlHandle,
    idle_runners: Mutex<Vec<ExecRunner>>,
}

impl PtraceAddressSpace {
    /// Return the host PID of the backing stub process (useful for diagnostics
    /// and verifying zero-zombie cleanup in tests).
    pub fn stub_pid(&self) -> i32 {
        self.ctrl.stub_pid
    }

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

/// Virtual CPU handle for [`PtracePlatform`].
///
/// Freely [`Send`] across arbitrary OS threads without losing ptrace ownership.
pub struct PtraceVcpu {
    id: VcpuId,
    kick: Arc<VcpuKickState>,
    registry: Arc<RwLock<HashMap<VcpuId, Arc<VcpuKickState>>>>,
}

impl PtraceVcpu {
    /// Return this vCPU's [`VcpuId`].
    pub fn id(&self) -> VcpuId {
        self.id
    }
}

impl Drop for PtraceVcpu {
    fn drop(&mut self) {
        let mut map = self.registry.write().unwrap_or_else(|e| e.into_inner());
        if map
            .get(&self.id)
            .is_some_and(|existing| Arc::ptr_eq(existing, &self.kick))
        {
            map.remove(&self.id);
        }
    }
}

impl Platform for PtracePlatform {
    type AddressSpace = PtraceAddressSpace;
    type Vcpu = PtraceVcpu;

    fn caps(&self) -> PlatformCaps {
        PlatformCaps {
            arch: ArchKind::Arm64,
            cpu_feature_masking: false,
            native_dirty_tracking: false,
            precise_fault_access: false,
        }
    }

    fn layout(&self) -> AddressSpaceLayout {
        ARM64_LAYOUT
    }

    fn new_address_space(&self) -> Result<Self::AddressSpace, PlatformError> {
        let ctrl = CtrlHandle::spawn(self.stub)?;
        Ok(PtraceAddressSpace {
            ctrl,
            idle_runners: Mutex::new(Vec::new()),
        })
    }

    fn new_vcpu(&self, cfg: &VcpuConfig) -> Result<Self::Vcpu, PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        if map.contains_key(&cfg.id) {
            return Err(PlatformError::InvalidArgument);
        }
        let kick = Arc::new(VcpuKickState::new());
        map.insert(cfg.id, Arc::clone(&kick));
        Ok(PtraceVcpu {
            id: cfg.id,
            kick,
            registry: Arc::clone(&self.vcpus),
        })
    }

    fn map(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        src: MapSource,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        let resolved = resolve_map_source(&self.registry, &ARM64_LAYOUT, at, src)?;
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

    fn protect(
        &self,
        space: &Self::AddressSpace,
        at: GuestRange,
        prot: Prot,
    ) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.protect(at.start, at.len, prot_to_linux(prot))
    }

    fn unmap(&self, space: &Self::AddressSpace, at: GuestRange) -> Result<(), PlatformError> {
        validate_guest_range(&ARM64_LAYOUT, at)?;
        space.ctrl.unmap(at.start, at.len)
    }

    fn run(
        &self,
        vcpu: &mut Self::Vcpu,
        space: &Self::AddressSpace,
        regs: &mut Regs,
    ) -> Result<Exit, PlatformError> {
        self.run_inner(vcpu, space, regs, false)
    }

    fn kick(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let state = {
            let map = self.vcpus.read().unwrap_or_else(|e| e.into_inner());
            map.get(&vcpu)
                .cloned()
                .ok_or(PlatformError::InvalidArgument)?
        };
        state.request_kick();
        Ok(())
    }

    fn take_dirty(&self) -> Option<DirtyFrames> {
        None
    }
}
