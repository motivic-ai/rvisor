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
//!   `mm_struct`, each owned by a dedicated runner OS thread parked on an atomic
//!   futex handshake with bounded adaptive spin. On `AddressSpace::drop`, every
//!   runner flushes any live lazy FPSIMD state back to its `VcpuId`, detaches
//!   its `exec_tid` with `SIGSTOP`, and joins before the control thread sends
//!   `SIGKILL` and reaps `stub_pid`, guaranteeing zero zombies and zero hangs.

use core::arch::{asm, global_asm};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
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
use crate::sys::{self, errno_to_platform_error};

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
fn read_pt_and_tls(tid: i32, regs: &mut Regs) -> Result<(), PlatformError> {
    get_pt_regs(tid, &mut regs.pt)?;
    regs.tpidr_el0 = get_tls_reg(tid)?;
    Ok(())
}

/// Linux aarch64 `SYS_sched_setaffinity` (`asm-generic/unistd.h`).
const SYS_SCHED_SETAFFINITY: usize = 122;
/// Linux aarch64 `SYS_sched_getaffinity` (`asm-generic/unistd.h`).
const SYS_SCHED_GETAFFINITY: usize = 123;

/// Default bounded adaptive spin window (50 µs) for `CtrlHandle` and `ExecRunner`
/// thread hand-offs, matching `SeccompTrapPlatform`'s default spin cap.
const DEFAULT_HANDOFF_SPIN_NS: u64 = 50_000;
/// Match `SeccompTrapPlatform`'s `SPIN_MAX_LEVEL = 10` (`2^10 - 1 = 1023` skips
/// between probes under 1-CPU oversubscription -> <0.1% probe rate, below p99).
const SPIN_MAX_LEVEL: u32 = 10;
const WAIT_BIT: u32 = 1u32 << 31;
const SEQ_MASK: u32 = !WAIT_BIT;

/// Round-robin cursor spreading co-pinned tracer/tracee pairs across allowed host CPUs.
static COSCHED_RR: AtomicUsize = AtomicUsize::new(0);

const CPUSET_MAX_CPUS: usize = 1024;
const CPUSET_WORDS: usize = CPUSET_MAX_CPUS / 64;

/// Read the calling thread's `sched_getaffinity` mask and popcount.
///
/// Touches zero TLS/libc so it is safe on raw kernel threads (`ctrl_thread_entry`).
fn read_allowed_cpus() -> Option<([u64; CPUSET_WORDS], usize, usize)> {
    let mut allowed = [0u64; CPUSET_WORDS];
    // SAFETY: `allowed` is a valid 128-byte Linux `cpu_set_t` buffer.
    let ret = unsafe {
        sys::syscall3(
            SYS_SCHED_GETAFFINITY,
            0,
            core::mem::size_of_val(&allowed),
            allowed.as_mut_ptr() as usize,
        )
    };
    let bytes = sys::decode_ret(ret).ok()?;
    let words = (bytes / 8).min(CPUSET_WORDS);
    let mut count = 0usize;
    for &w in &allowed[..words] {
        count += w.count_ones() as usize;
    }
    Some((allowed, words, count))
}

/// Return the `pick`-th set CPU bit (0-indexed) in a Linux `cpu_set_t` word slice.
fn pick_nth_cpu_in_mask(allowed: &[u64], pick: usize) -> Option<usize> {
    let mut seen = 0usize;
    for (wi, &w) in allowed.iter().enumerate() {
        let mut bits = w;
        while bits != 0 {
            let b = bits.trailing_zeros() as usize;
            if seen == pick {
                return Some(wi * 64 + b);
            }
            seen += 1;
            bits &= bits - 1;
        }
    }
    None
}

/// Best-effort single-CPU affinity hint for a tracer/tracee pair so `ptrace` +
/// `wait4` ping-pong on the same core without cross-CPU wakeup IPIs or CFS
/// idle-CPU chasing.
///
/// Respects the current thread's `sched_getaffinity` mask (cpuset / `taskset`).
/// Pins self first, then `tracee_tid`; if pinning `tracee_tid` fails, restores
/// self's original affinity mask so neither thread is left pinned alone.
/// Touches zero TLS/libc so it is safe on raw kernel threads (`ctrl_thread_entry`).
fn coschedule_tracer_and_tracee(tracee_tid: i32) {
    let Some((allowed, words, count)) = read_allowed_cpus() else {
        return;
    };
    if count <= 1 {
        // Already confined to a single CPU (e.g. `taskset -c 0`); nothing to pin.
        return;
    }
    let pick = COSCHED_RR.fetch_add(1, Ordering::Relaxed) % count;
    let Some(cpu) = pick_nth_cpu_in_mask(&allowed[..words], pick) else {
        return;
    };
    let mut mask = [0u64; CPUSET_WORDS];
    mask[cpu / 64] = 1u64 << (cpu % 64);
    let mask_bytes = words * 8;
    // Pin self first; only proceed to pin `tracee_tid` if self succeeds.
    // SAFETY: `mask` is valid for `mask_bytes <= size_of_val(&mask)`.
    let r_self =
        unsafe { sys::syscall3(SYS_SCHED_SETAFFINITY, 0, mask_bytes, mask.as_ptr() as usize) };
    if sys::decode_ret(r_self).is_err() {
        return;
    }
    // SAFETY: `mask` is valid for `mask_bytes <= size_of_val(&mask)`.
    let r_tracee = unsafe {
        sys::syscall3(
            SYS_SCHED_SETAFFINITY,
            tracee_tid as usize,
            mask_bytes,
            mask.as_ptr() as usize,
        )
    };
    if sys::decode_ret(r_tracee).is_err() {
        // Roll back self's affinity mask so the tracer is not stranded on one CPU.
        let _ = unsafe {
            sys::syscall3(
                SYS_SCHED_SETAFFINITY,
                0,
                mask_bytes,
                allowed.as_ptr() as usize,
            )
        };
    }
}

#[inline]
fn read_cntfrq() -> u64 {
    let val: u64;
    // SAFETY: `cntfrq_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {v}, cntfrq_el0", v = out(reg) val, options(nomem, nostack, preserves_flags));
    }
    val
}

#[inline]
fn read_cntvct() -> u64 {
    let val: u64;
    // SAFETY: `cntvct_el0` is readable from EL0 on Linux arm64.
    unsafe {
        asm!("mrs {v}, cntvct_el0", v = out(reg) val, options(nomem, nostack, preserves_flags));
    }
    val
}

fn handoff_spin_ticks() -> u64 {
    // On a single-CPU affinity mask (`taskset -c 0` / 1-vCPU container), caller
    // and peer cannot run concurrently, so spinning only burns CPU until preemption.
    if let Some((_, _, count)) = read_allowed_cpus()
        && count <= 1
    {
        return 0;
    }
    static TICKS: OnceLock<u64> = OnceLock::new();
    *TICKS.get_or_init(|| {
        let freq = read_cntfrq();
        if freq == 0 {
            return 0;
        }
        let ticks = ((DEFAULT_HANDOFF_SPIN_NS as u128) * (freq as u128)) / 1_000_000_000u128;
        u64::try_from(ticks)
            .unwrap_or(1u64 << 62)
            .clamp(1, 1u64 << 62)
    })
}

#[derive(Default)]
struct SpinBackoff {
    skip: AtomicU32,
    level: AtomicU32,
}

impl SpinBackoff {
    #[inline]
    fn try_spin(&self) -> bool {
        let skip = self.skip.load(Ordering::Relaxed);
        if skip == 0 {
            return true;
        }
        self.skip.store(skip - 1, Ordering::Relaxed);
        false
    }

    #[inline]
    fn hit(&self) {
        if self.level.load(Ordering::Relaxed) != 0 {
            self.level.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    fn miss(&self) {
        let level = (self.level.load(Ordering::Relaxed) + 1).min(SPIN_MAX_LEVEL);
        self.level.store(level, Ordering::Relaxed);
        self.skip.store((1 << level) - 1, Ordering::Relaxed);
    }
}

/// Thread-local (non-atomic) counterpart to [`SpinBackoff`] for dedicated peer threads
/// (`ctrl_thread_entry` and `exec_runner_main`).
#[derive(Default)]
struct LocalSpinBackoff {
    skip: u32,
    level: u32,
}

impl LocalSpinBackoff {
    #[inline]
    fn try_spin(&mut self) -> bool {
        if self.skip == 0 {
            return true;
        }
        self.skip -= 1;
        false
    }

    #[inline]
    fn hit(&mut self) {
        self.level = 0;
    }

    #[inline]
    fn miss(&mut self) {
        self.level = (self.level + 1).min(SPIN_MAX_LEVEL);
        self.skip = (1 << self.level) - 1;
    }
}

#[inline]
fn next_seq(seq: u32) -> u32 {
    seq.wrapping_add(1) & SEQ_MASK
}

#[inline]
fn publish_seq(state: &AtomicU32, next: u32) {
    debug_assert_eq!(next & WAIT_BIT, 0);
    let prev = state.swap(next, Ordering::AcqRel);
    if (prev & WAIT_BIT) != 0 {
        sys::futex_wake_private(state, 1);
    }
}

/// Wait until `(state & SEQ_MASK) == target`, spinning up to `spin_ticks` first.
///
/// Returns `true` if `target` was observed without sleeping in `futex_wait_private`.
/// Touches zero TLS/alloc/libc so it is safe on raw kernel threads (`ctrl_thread_entry`).
#[inline]
fn wait_for_seq(state: &AtomicU32, target: u32, spin_ticks: u64) -> bool {
    if (state.load(Ordering::Acquire) & SEQ_MASK) == target {
        return true;
    }
    if spin_ticks > 0 {
        let start = read_cntvct();
        loop {
            core::hint::spin_loop();
            if (state.load(Ordering::Acquire) & SEQ_MASK) == target {
                return true;
            }
            if read_cntvct().wrapping_sub(start) >= spin_ticks {
                break;
            }
        }
    }
    loop {
        let cur = state.load(Ordering::Acquire);
        if (cur & SEQ_MASK) == target {
            return false;
        }
        let marked = cur | WAIT_BIT;
        if cur != marked
            && state
                .compare_exchange(cur, marked, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            continue;
        }
        sys::futex_wait_private(state, marked);
    }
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
const CTRL_SEQ_READY: u32 = 1;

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
    /// Monotonic 31-bit sequence number + `WAIT_BIT`, synchronized via `AcqRel` + futex.
    state: AtomicU32,
    spin_ticks: u64,
    stub: StubPage,
    init_res: UnsafeCell<Result<i32, PlatformError>>,
    cmd: UnsafeCell<CtrlCmd>,
    resp: UnsafeCell<CtrlResp>,
}

// SAFETY: Access to `init_res`, `cmd`, and `resp` is strictly sequenced by
// `AcqRel` sequence transitions on `state` and caller-side `call_lock`.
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
    /// Serializes concurrent callers issuing control commands and tracks the current odd seq.
    call_lock: Mutex<u32>,
    backoff: SpinBackoff,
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
        .map_err(errno_to_platform_error)?;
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
            return Err(errno_to_platform_error(e));
        }
        let stack_top = (stack_map_base + CTRL_MAP_SIZE) & !15usize;

        let shared_box = Box::new(CtrlShared {
            ctid: AtomicU32::new(1),
            state: AtomicU32::new(CTRL_STATE_INIT),
            spin_ticks: handoff_spin_ticks(),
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
        if let Err(e) = sys::rt_sigprocmask(SIG_SETMASK, Some(&all_masked), Some(&mut old_mask)) {
            // SAFETY: Control thread was never cloned; safe to reclaim immediately.
            unsafe {
                let _ = sys::munmap(stack_map_base, CTRL_MAP_SIZE);
                drop(Box::from_raw(shared_ptr));
            }
            return Err(errno_to_platform_error(e));
        }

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
            return Err(errno_to_platform_error(e));
        }

        // Wait for `ctrl_thread_entry` to complete `start_stub_leader`.
        // SAFETY: `shared_ptr` is live and valid.
        let shared = unsafe { &*shared_ptr };
        let _ = wait_for_seq(&shared.state, CTRL_SEQ_READY, 0);

        // SAFETY: `ctrl_thread_entry` wrote `init_res` before publishing `CTRL_SEQ_READY`.
        let init_res = unsafe { *shared.init_res.get() };
        match init_res {
            Ok(stub_pid) => Ok(Self {
                stub_pid,
                shared: shared_ptr,
                stack_map_base,
                call_lock: Mutex::new(CTRL_SEQ_READY),
                backoff: SpinBackoff::default(),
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
        let mut cur_seq = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` remains live until `shutdown()` (called in `Drop`).
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(*cur_seq);
        let resp_seq = next_seq(req_seq);
        // SAFETY: `call_lock` guarantees exclusive caller access while peer is idle at `*cur_seq`.
        unsafe { *shared.cmd.get() = cmd };
        publish_seq(&shared.state, req_seq);

        let spin_ticks = if self.backoff.try_spin() {
            shared.spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, resp_seq, spin_ticks);
        if spin_ticks > 0 {
            if hit {
                self.backoff.hit();
            } else {
                self.backoff.miss();
            }
        }

        // SAFETY: Thread wrote `resp` before publishing `resp_seq`.
        let resp = unsafe { *shared.resp.get() };
        *cur_seq = resp_seq;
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
        let mut cur_seq = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: `self.shared` is live until we finish waiting for `ctid == 0`.
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(*cur_seq);
        unsafe { *shared.cmd.get() = CtrlCmd::Shutdown };
        publish_seq(&shared.state, req_seq);
        *cur_seq = req_seq;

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
            publish_seq(&shared.state, CTRL_SEQ_READY);
            pair
        }
        Err(err) => {
            unsafe { *shared.init_res.get() = Err(err) };
            publish_seq(&shared.state, CTRL_SEQ_READY);
            raw_thread_exit();
        }
    };

    coschedule_tracer_and_tracee(stub_pid);
    let mut cur_seq = CTRL_SEQ_READY;
    let mut peer_backoff = LocalSpinBackoff::default();
    loop {
        let req_seq = next_seq(cur_seq);
        let spin = if peer_backoff.try_spin() {
            shared.spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, req_seq, spin);
        if spin > 0 {
            if hit {
                peer_backoff.hit();
            } else {
                peer_backoff.miss();
            }
        }

        // SAFETY: Caller wrote `cmd` before publishing `req_seq`.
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
                .map_err(errno_to_platform_error)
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
                .map_err(errno_to_platform_error);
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
                .map_err(errno_to_platform_error);
                CtrlResp::Unit(res)
            }
            CtrlCmd::CloneExecThread => {
                let res = clone_exec_thread_in_stub(stub_pid, &init_regs, stub);
                CtrlResp::Tid(res)
            }
            CtrlCmd::Shutdown => break,
        };

        // SAFETY: Caller is waiting for `resp_seq`.
        let resp_seq = next_seq(req_seq);
        unsafe { *shared.resp.get() = resp };
        publish_seq(&shared.state, resp_seq);
        cur_seq = resp_seq;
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
    let stub_pid = sys::decode_ret(raw).map_err(errno_to_platform_error)? as i32;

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
            Err(errno_to_platform_error(e))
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
    .map_err(errno_to_platform_error)? as i32;

    // Wait for the `CLONE_PTRACE` initial `SIGSTOP` on `new_tid`.
    let (_, status) =
        sys::wait4(new_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform_error)?;
    if !sys::wifstopped(status) || sys::wstopsig(status) != SIGSTOP {
        return Err(PlatformError::Backend(Errno::EIO.raw()));
    }

    // Detach while delivering `SIGSTOP` so `new_tid` stays safely in group-stop
    // until an `ExecRunner` OS thread calls `PTRACE_ATTACH`.
    // SAFETY: `new_tid` is stopped in ptrace-stop owned by this thread.
    unsafe { sys::ptrace(sys::PTRACE_DETACH, new_tid, 0, SIGSTOP as usize) }
        .map_err(errno_to_platform_error)?;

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
    /// Fast atomic mirror of `inner.pending` so uncontended `run()` skips locking `inner`.
    pending_fast: AtomicBool,
    inner: Mutex<KickInner>,
}

impl VcpuKickState {
    fn new() -> Self {
        Self {
            pending_fast: AtomicBool::new(false),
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
        self.pending_fast.store(true, Ordering::Release);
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

    #[inline]
    fn take_pending(&self) -> bool {
        if !self.pending_fast.load(Ordering::Acquire) {
            return false;
        }
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.pending_fast.store(false, Ordering::Release);
        core::mem::replace(&mut guard.pending, false)
    }
}

// ============================================================================
// Execution runner OS thread (owns one cloned exec_tid in stub_pid)
// ============================================================================

const RUNNER_STATE_INIT: u32 = 0;
const RUNNER_SEQ_READY: u32 = 1;

static NEXT_RUNNER_ID: AtomicU64 = AtomicU64::new(1);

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

#[derive(Copy, Clone)]
enum RunnerCmd {
    Run {
        regs: *mut Regs,
        /// Non-null only when FPSIMD registers must be loaded into `exec_tid` before resuming.
        fp_to_load: *const FpState,
        kick: *const VcpuKickState,
        workaround: SyscallWorkaroundMode,
    },
    PullFp {
        out: *mut FpState,
    },
    Shutdown,
}

enum RunnerResp {
    Run(Result<Exit, PlatformError>),
    Unit(Result<(), PlatformError>),
}

struct RunnerShared {
    /// Monotonic 31-bit sequence number + `WAIT_BIT`, synchronized via `AcqRel` + futex.
    state: AtomicU32,
    caller_spin_ticks: u64,
    peer_spin_ticks: u64,
    init_res: UnsafeCell<Result<(), PlatformError>>,
    cmd: UnsafeCell<RunnerCmd>,
    resp: UnsafeCell<RunnerResp>,
}

// SAFETY: Access to `init_res`, `cmd`, and `resp` is strictly sequenced by
// `AcqRel` sequence transitions on `state` and caller-side `ExecRunner::call_lock`.
// Raw pointers inside `RunnerCmd::Run`/`PullFp` remain valid for the duration of
// the synchronous call until `exec_runner_main` publishes the response sequence.
unsafe impl Send for RunnerShared {}
unsafe impl Sync for RunnerShared {}

struct RunnerCallState {
    seq: u32,
    /// Which vCPU's live FPSIMD register file currently resides in `exec_tid`.
    owner: Option<(VcpuId, Weak<PtraceVcpuState>)>,
    shut_down: bool,
}

struct ExecRunner {
    id: u64,
    shared: *mut RunnerShared,
    /// Serializes all RPCs to `exec_runner_main` and guards `owner`/`shut_down`.
    ///
    /// Lock order: `ExecRunner::call_lock` MUST be acquired before `PtraceVcpuState::fp`,
    /// never nested with another `ExecRunner::call_lock` or `PtraceAddressSpace::idle_runners`.
    call_lock: Mutex<RunnerCallState>,
    backoff: SpinBackoff,
    join: Mutex<Option<JoinHandle<()>>>,
}

// SAFETY: `ExecRunner` exclusively owns `shared` until `Drop` (which calls `shutdown()`
// and joins `exec_runner_main` before freeing `shared`). All requests are serialized by
// `call_lock`.
unsafe impl Send for ExecRunner {}
unsafe impl Sync for ExecRunner {}

impl Drop for ExecRunner {
    fn drop(&mut self) {
        self.shutdown();
        // SAFETY: `shutdown()` has joined `exec_runner_main`, so no other thread can access `shared`.
        unsafe {
            drop(Box::from_raw(self.shared));
        }
    }
}

impl ExecRunner {
    fn spawn(stub_tgid: i32, exec_tid: i32) -> Result<Arc<Self>, PlatformError> {
        let shared_box = Box::new(RunnerShared {
            state: AtomicU32::new(RUNNER_STATE_INIT),
            caller_spin_ticks: handoff_spin_ticks(),
            peer_spin_ticks: handoff_spin_ticks(),
            init_res: UnsafeCell::new(Err(PlatformError::Backend(Errno::EIO.raw()))),
            cmd: UnsafeCell::new(RunnerCmd::Shutdown),
            resp: UnsafeCell::new(RunnerResp::Unit(Ok(()))),
        });
        let shared_ptr = Box::into_raw(shared_box);
        let shared_addr = shared_ptr as usize;

        let join = match thread::Builder::new()
            .name("rvisor-ptrace-exec".to_owned())
            .spawn(move || {
                exec_runner_main(stub_tgid, exec_tid, shared_addr as *const RunnerShared)
            }) {
            Ok(h) => h,
            Err(e) => {
                // SAFETY: Thread was never spawned; safe to reclaim immediately.
                unsafe {
                    drop(Box::from_raw(shared_ptr));
                }
                return Err(PlatformError::Backend(
                    e.raw_os_error().unwrap_or(Errno::ENOMEM.raw()),
                ));
            }
        };

        // SAFETY: `shared_ptr` remains valid until `join` completes.
        let shared = unsafe { &*shared_ptr };
        let _ = wait_for_seq(&shared.state, RUNNER_SEQ_READY, 0);
        // SAFETY: `exec_runner_main` wrote `init_res` before publishing `RUNNER_SEQ_READY`.
        let init_res = unsafe { *shared.init_res.get() };

        match init_res {
            Ok(()) => Ok(Arc::new(Self {
                id: NEXT_RUNNER_ID.fetch_add(1, Ordering::Relaxed),
                shared: shared_ptr,
                call_lock: Mutex::new(RunnerCallState {
                    seq: RUNNER_SEQ_READY,
                    owner: None,
                    shut_down: false,
                }),
                backoff: SpinBackoff::default(),
                join: Mutex::new(Some(join)),
            })),
            Err(err) => {
                let _ = join.join();
                // SAFETY: `exec_runner_main` exited on attach failure and has been joined.
                unsafe {
                    drop(Box::from_raw(shared_ptr));
                }
                Err(err)
            }
        }
    }

    #[inline]
    fn call_locked(&self, call: &mut RunnerCallState, cmd: RunnerCmd) -> RunnerResp {
        // SAFETY: `self.shared` remains live until `Drop` after `join`.
        let shared = unsafe { &*self.shared };
        let req_seq = next_seq(call.seq);
        let resp_seq = next_seq(req_seq);
        // SAFETY: `call_lock` guarantees exclusive caller access while peer is idle at `call.seq`.
        unsafe { *shared.cmd.get() = cmd };
        publish_seq(&shared.state, req_seq);

        let spin_ticks = if self.backoff.try_spin() {
            shared.caller_spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, resp_seq, spin_ticks);
        if spin_ticks > 0 {
            if hit {
                self.backoff.hit();
            } else {
                self.backoff.miss();
            }
        }

        // SAFETY: `exec_runner_main` wrote `resp` before publishing `resp_seq`.
        let resp = unsafe { core::ptr::replace(shared.resp.get(), RunnerResp::Unit(Ok(()))) };
        call.seq = resp_seq;
        resp
    }

    #[inline]
    fn send_run_locked(
        &self,
        call: &mut RunnerCallState,
        regs: &mut Regs,
        fp_to_load: Option<&FpState>,
        kick: &VcpuKickState,
        workaround: SyscallWorkaroundMode,
    ) -> Result<Exit, PlatformError> {
        let cmd = RunnerCmd::Run {
            regs: regs as *mut Regs,
            fp_to_load: fp_to_load.map_or(core::ptr::null(), |fp| fp as *const FpState),
            kick: kick as *const VcpuKickState,
            workaround,
        };
        match self.call_locked(call, cmd) {
            RunnerResp::Run(res) => res,
            RunnerResp::Unit(_) => unreachable!(),
        }
    }

    fn send_pull_fp_locked(&self, call: &mut RunnerCallState) -> Result<FpState, PlatformError> {
        let mut out = FpState::default();
        let cmd = RunnerCmd::PullFp {
            out: &mut out as *mut FpState,
        };
        match self.call_locked(call, cmd) {
            RunnerResp::Unit(res) => res.map(|()| out),
            RunnerResp::Run(_) => unreachable!(),
        }
    }

    /// Flush live FPSIMD state from this runner back into `target_state` if this runner
    /// currently owns `target_vcpu` (`target_state`) and has not shut down.
    fn evict_if_owner(&self, target_vcpu: VcpuId, target_state: &PtraceVcpuState) {
        let mut call = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
        if call.shut_down {
            return;
        }
        if !call.owner.as_ref().is_some_and(|(id, weak)| {
            *id == target_vcpu && core::ptr::eq(weak.as_ptr(), target_state)
        }) {
            return;
        }
        if let Ok(pulled) = self.send_pull_fp_locked(&mut call) {
            let mut fp = target_state.fp.lock().unwrap_or_else(|e| e.into_inner());
            if !fp.dirty && fp.live_runner_matches(self.id) {
                fp.cached = pulled;
                fp.live_runner = None;
                target_state.live_runner_id.store(0, Ordering::Release);
            }
        }
        call.owner = None;
    }

    fn shutdown(&self) {
        {
            let mut call = self.call_lock.lock().unwrap_or_else(|e| e.into_inner());
            if call.shut_down {
                drop(call);
                if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    let _ = handle.join();
                }
                return;
            }
            // Save any live vCPU FPSIMD state before detaching and tearing down `exec_tid`
            // so `get_fp_state` or moving that vCPU to another space stays exact after
            // `destroy_address_space`.
            if let Some((_, weak_state)) = call.owner.take()
                && let Some(state) = weak_state.upgrade()
                && let Ok(pulled) = self.send_pull_fp_locked(&mut call)
            {
                let mut fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
                if !fp.dirty && fp.live_runner_matches(self.id) {
                    fp.cached = pulled;
                    fp.live_runner = None;
                    state.live_runner_id.store(0, Ordering::Release);
                }
            }
            call.shut_down = true;
            // SAFETY: `self.shared` remains live until `handle.join()` finishes below.
            let shared = unsafe { &*self.shared };
            let req_seq = next_seq(call.seq);
            unsafe { *shared.cmd.get() = RunnerCmd::Shutdown };
            publish_seq(&shared.state, req_seq);
            call.seq = req_seq;
        }
        if let Some(handle) = self.join.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }
}

fn exec_runner_main(stub_tgid: i32, exec_tid: i32, shared_ptr: *const RunnerShared) {
    // SAFETY: `shared_ptr` stays live until this thread exits and is joined.
    let shared = unsafe { &*shared_ptr };
    let attach_res = (|| -> Result<(), PlatformError> {
        // SAFETY: `exec_tid` is a stopped thread inside `stub_tgid` detached with `SIGSTOP`.
        unsafe { sys::ptrace(sys::PTRACE_ATTACH, exec_tid, 0, 0) }
            .map_err(errno_to_platform_error)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform_error)?;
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
        .map_err(errno_to_platform_error)?;
        Ok(())
    })();

    // SAFETY: Caller is blocked in `spawn` waiting for `RUNNER_SEQ_READY`.
    unsafe { *shared.init_res.get() = attach_res };
    publish_seq(&shared.state, RUNNER_SEQ_READY);
    if attach_res.is_err() {
        return;
    }

    coschedule_tracer_and_tracee(exec_tid);
    let mut cur_seq = RUNNER_SEQ_READY;
    let mut cached_tpidr_el0: Option<u64> = None;
    let mut peer_backoff = LocalSpinBackoff::default();

    loop {
        let req_seq = next_seq(cur_seq);
        let spin = if peer_backoff.try_spin() {
            shared.peer_spin_ticks
        } else {
            0
        };
        let hit = wait_for_seq(&shared.state, req_seq, spin);
        if spin > 0 {
            if hit {
                peer_backoff.hit();
            } else {
                peer_backoff.miss();
            }
        }

        // SAFETY: Caller wrote `cmd` before publishing `req_seq` and remains blocked
        // until we publish `resp_seq` (or exits on `Shutdown`).
        let cmd = unsafe { *shared.cmd.get() };
        let resp = match cmd {
            RunnerCmd::Run {
                regs,
                fp_to_load,
                kick,
                workaround,
            } => {
                // SAFETY: Caller holds `&mut Regs`, optional `&FpState`, and `&VcpuKickState`
                // alive across this synchronous call.
                let regs_ref = unsafe { &mut *regs };
                let fp_opt = if fp_to_load.is_null() {
                    None
                } else {
                    Some(unsafe { &*fp_to_load })
                };
                let kick_ref = unsafe { &*kick };
                let res = run_guest_once(
                    stub_tgid,
                    exec_tid,
                    regs_ref,
                    fp_opt,
                    &mut cached_tpidr_el0,
                    kick_ref,
                    workaround,
                );
                RunnerResp::Run(res)
            }
            RunnerCmd::PullFp { out } => {
                // SAFETY: Caller holds `&mut FpState` alive across this synchronous call.
                let out_ref = unsafe { &mut *out };
                RunnerResp::Unit(get_fp_regs(exec_tid, out_ref))
            }
            RunnerCmd::Shutdown => {
                // Detach cleanly with `SIGSTOP` so no non-leader tracee blocks
                // `stub_pid` reaping when `CtrlHandle::shutdown` sends `SIGKILL`.
                if unsafe { sys::ptrace(sys::PTRACE_DETACH, exec_tid, 0, SIGSTOP as usize) }
                    .is_err()
                {
                    let _ = sys::wait4(exec_tid, sys::__WALL | sys::WNOHANG);
                }
                return;
            }
        };

        let resp_seq = next_seq(req_seq);
        // SAFETY: Caller is waiting for `resp_seq`.
        unsafe { *shared.resp.get() = resp };
        publish_seq(&shared.state, resp_seq);
        cur_seq = resp_seq;
    }
}

fn drain_pending_signal(exec_tid: i32, expected_sig: i32) -> Result<(), PlatformError> {
    loop {
        // SAFETY: `exec_tid` is stopped in ptrace-stop owned by this thread.
        unsafe { sys::ptrace(sys::PTRACE_SYSEMU, exec_tid, 0, 0) }
            .map_err(errno_to_platform_error)?;
        let (_, status) =
            sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED).map_err(errno_to_platform_error)?;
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
    fp_to_load: Option<&FpState>,
    cached_tpidr_el0: &mut Option<u64>,
    kick: &VcpuKickState,
    workaround: SyscallWorkaroundMode,
) -> Result<Exit, PlatformError> {
    // Load guest general registers, optional FP/SIMD state (on vCPU switch or after
    // `set_fp_state`), and `tpidr_el0` (only when changed from the tracee's last value).
    if let Err(e) = set_pt_regs(exec_tid, &regs.pt) {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    if let Some(fp) = fp_to_load
        && let Err(e) = set_fp_regs(exec_tid, fp)
    {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    if *cached_tpidr_el0 != Some(regs.tpidr_el0) {
        if let Err(e) = set_tls_reg(exec_tid, regs.tpidr_el0) {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
    }

    // Arm kick tracking atomically. If a kick arrived before we enter
    // `PTRACE_SYSEMU`, consume it immediately without executing guest code.
    {
        let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.pending {
            guard.pending = false;
            kick.pending_fast.store(false, Ordering::Release);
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
            *cached_tpidr_el0 = None;
            return Err(errno_to_platform_error(e));
        }

        let (_, status) = match sys::wait4(exec_tid, sys::__WALL | sys::WUNTRACED) {
            Ok(v) => v,
            Err(e) => {
                let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.running = None;
                guard.sent_sig = false;
                *cached_tpidr_el0 = None;
                return Err(errno_to_platform_error(e));
            }
        };

        if !sys::wifstopped(status) {
            let mut guard = kick.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.running = None;
            guard.sent_sig = false;
            *cached_tpidr_el0 = None;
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
                kick.pending_fast.store(false, Ordering::Release);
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
        if let Err(e) = read_pt_and_tls(exec_tid, regs) {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
        return Ok(Exit::Kicked);
    }

    if stop_sig == (SIGTRAP | SYSCALL_STOP_BIT) {
        let read_res = match workaround {
            SyscallWorkaroundMode::UnconditionalClearSyscallno => (|| {
                // Clear `pt_regs->syscallno = -1` (`NO_SYSCALL`) BEFORE triggering
                // the `x7` signal-delivery-stop so Linux `do_signal()` never falsely
                // rewinds `pc` (even for `w8 < -1`) and never clobbers `x8 = 128`
                // on `-ERESTART_RESTARTBLOCK` (`-516`), without modifying `x8`.
                clear_arm_syscallno(exec_tid)?;
                let expected_sig = if extra_kick_pending {
                    SIG_KICK
                } else {
                    sys::tgkill(stub_tgid, exec_tid, SIG_X7_WORKAROUND)
                        .map_err(errno_to_platform_error)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_pt_and_tls(exec_tid, regs)
            })(),
            SyscallWorkaroundMode::ConditionalClearSyscallno => (|| {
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
                        .map_err(errno_to_platform_error)?;
                    SIG_X7_WORKAROUND
                };
                drain_pending_signal(exec_tid, expected_sig)?;
                read_pt_and_tls(exec_tid, regs)
            })(),
            SyscallWorkaroundMode::SkipForBench => (|| {
                read_pt_and_tls(exec_tid, regs)?;
                if extra_kick_pending {
                    drain_pending_signal(exec_tid, SIG_KICK)?;
                }
                Ok(())
            })(),
        };
        if let Err(e) = read_res {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
        *cached_tpidr_el0 = Some(regs.tpidr_el0);
        regs.save_orig_x0();
        return Ok(Exit::Syscall);
    }

    // Synchronous fault or trap: read `siginfo_t` and registers BEFORE draining
    // any concurrent `SIG_KICK` so `siginfo` is not overwritten.
    let siginfo = match get_siginfo(exec_tid) {
        Ok(si) => si,
        Err(e) => {
            *cached_tpidr_el0 = None;
            return Err(e);
        }
    };
    if let Err(e) = read_pt_and_tls(exec_tid, regs) {
        *cached_tpidr_el0 = None;
        return Err(e);
    }
    *cached_tpidr_el0 = Some(regs.tpidr_el0);
    if extra_kick_pending && let Err(e) = drain_pending_signal(exec_tid, SIG_KICK) {
        *cached_tpidr_el0 = None;
        return Err(e);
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

struct VcpuFpState {
    cached: FpState,
    /// True when `cached` is newer than any `ExecRunner`'s tracee registers (initial or `set_fp_state`).
    dirty: bool,
    /// Runner whose `exec_tid` currently holds this vCPU's live FPSIMD register file.
    live_runner: Option<Weak<ExecRunner>>,
}

impl VcpuFpState {
    #[inline]
    fn live_runner_matches(&self, runner_id: u64) -> bool {
        self.live_runner
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|r| r.id == runner_id)
    }
}

struct PtraceVcpuState {
    kick: Arc<VcpuKickState>,
    /// Fast atomic mirror of `fp.lock().dirty` so steady-state `run()` avoids locking `fp`.
    fp_dirty: AtomicBool,
    /// Atomic mirror of `fp.lock().live_runner`'s runner id (0 when `None`), so `run()`
    /// does not mistake a runner's stale `call.owner` after `reset_vcpu` or `set_fp_state`
    /// for live ownership of this vCPU's current FP state.
    live_runner_id: AtomicU64,
    /// Last `ExecRunner::id` this vCPU ran on, used as a checkout hint to avoid FP ping-pong.
    preferred_runner: AtomicU64,
    fp: Mutex<VcpuFpState>,
}

impl PtraceVcpuState {
    fn new() -> Self {
        Self {
            kick: Arc::new(VcpuKickState::new()),
            fp_dirty: AtomicBool::new(true),
            live_runner_id: AtomicU64::new(0),
            preferred_runner: AtomicU64::new(0),
            fp: Mutex::new(VcpuFpState {
                cached: FpState::default(),
                dirty: true,
                live_runner: None,
            }),
        }
    }
}

fn clear_live_runner(vcpu_state: &PtraceVcpuState, runner_id: u64) {
    let mut fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
    if !fp.dirty && fp.live_runner_matches(runner_id) {
        fp.live_runner = None;
        vcpu_state.live_runner_id.store(0, Ordering::Release);
    }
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
        let preferred = vcpu_state.preferred_runner.load(Ordering::Relaxed);
        let checkout = space_arc.checkout_runner(preferred)?;
        let runner = checkout.runner();

        let mut call = runner.call_lock.lock().unwrap_or_else(|e| e.into_inner());

        // Fast path: same vCPU back on the same runner with no intervening `set_fp_state`
        // or `reset_vcpu`. Skips `vcpu.fp` locking and both `PTRACE_{GET,SET}REGSET(NT_PRFPREG)`.
        if !call.shut_down
            && call.owner.as_ref().is_some_and(|(id, weak)| {
                *id == vcpu && core::ptr::eq(weak.as_ptr(), Arc::as_ptr(&vcpu_state))
            })
            && vcpu_state.live_runner_id.load(Ordering::Acquire) == runner.id
            && !vcpu_state.fp_dirty.load(Ordering::Acquire)
        {
            let res = runner.send_run_locked(&mut call, regs, None, &vcpu_state.kick, workaround);
            if res.is_err() {
                call.owner = None;
                clear_live_runner(&vcpu_state, runner.id);
            }
            return res;
        }

        // Slow path: first run, `set_fp_state`, runner switch, or vCPU eviction.
        loop {
            if call.shut_down {
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }
            if let Some((other_id, other_weak)) = call.owner.as_ref() {
                if *other_id != vcpu
                    || !core::ptr::eq(other_weak.as_ptr(), Arc::as_ptr(&vcpu_state))
                {
                    let other_weak = Weak::clone(other_weak);
                    if let Some(other_state) = other_weak.upgrade()
                        && let Ok(pulled) = runner.send_pull_fp_locked(&mut call)
                    {
                        let mut fp = other_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                        if !fp.dirty && fp.live_runner_matches(runner.id) {
                            fp.cached = pulled;
                            fp.live_runner = None;
                            other_state.live_runner_id.store(0, Ordering::Release);
                        }
                    }
                    call.owner = None;
                } else if vcpu_state.live_runner_id.load(Ordering::Acquire) != runner.id {
                    // Stale ownership left on this runner from before `set_fp_state`;
                    // drop it so `prev_runner` eviction below still runs.
                    call.owner = None;
                }
            }
            if call.owner.is_none() {
                let prev_runner = {
                    let fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                    if fp.dirty {
                        None
                    } else {
                        fp.live_runner.as_ref().and_then(Weak::upgrade)
                    }
                };
                if let Some(prev) = prev_runner
                    && prev.id != runner.id
                {
                    // Drop `runner.call_lock` before locking `prev.call_lock` (and drop `prev`
                    // before re-locking `runner.call_lock` in case `prev` is the last `Arc`
                    // and invokes `ExecRunner::drop` -> `shutdown`) to keep lock order acyclic.
                    drop(call);
                    prev.evict_if_owner(vcpu, &vcpu_state);
                    drop(prev);
                    call = runner.call_lock.lock().unwrap_or_else(|e| e.into_inner());
                    continue;
                }
            }

            let fp_to_load = {
                let mut fp = vcpu_state.fp.lock().unwrap_or_else(|e| e.into_inner());
                let cached = fp.cached;
                fp.dirty = false;
                vcpu_state.fp_dirty.store(false, Ordering::Release);
                fp.live_runner = Some(Arc::downgrade(runner));
                vcpu_state
                    .live_runner_id
                    .store(runner.id, Ordering::Release);
                vcpu_state
                    .preferred_runner
                    .store(runner.id, Ordering::Relaxed);
                cached
            };
            call.owner = Some((vcpu, Arc::downgrade(&vcpu_state)));
            let res = runner.send_run_locked(
                &mut call,
                regs,
                Some(&fp_to_load),
                &vcpu_state.kick,
                workaround,
            );
            if res.is_err() {
                call.owner = None;
                clear_live_runner(&vcpu_state, runner.id);
            }
            return res;
        }
    }
}

/// Guest address space backed by a dedicated Linux stub process (`mm_struct`).
struct PtraceAddressSpace {
    ctrl: CtrlHandle,
    idle_runners: Mutex<Vec<Arc<ExecRunner>>>,
}

impl PtraceAddressSpace {
    fn checkout_runner(&self, preferred_id: u64) -> Result<RunnerCheckout<'_>, PlatformError> {
        let existing = {
            let mut guard = self.idle_runners.lock().unwrap_or_else(|e| e.into_inner());
            if preferred_id != 0 {
                if guard.last().is_some_and(|r| r.id == preferred_id) {
                    guard.pop()
                } else if let Some(idx) = guard.iter().position(|r| r.id == preferred_id) {
                    Some(guard.swap_remove(idx))
                } else {
                    guard.pop()
                }
            } else {
                guard.pop()
            }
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
    runner: Option<Arc<ExecRunner>>,
}

impl RunnerCheckout<'_> {
    fn runner(&self) -> &Arc<ExecRunner> {
        self.runner
            .as_ref()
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
        map.insert(cfg.id, Arc::new(PtraceVcpuState::new()));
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

    fn reset_vcpu(&self, vcpu: VcpuId) -> Result<(), PlatformError> {
        let mut map = self.vcpus.write().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = map.get_mut(&vcpu) else {
            return Err(PlatformError::InvalidArgument);
        };
        *slot = Arc::new(PtraceVcpuState::new());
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
        let live = {
            let fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
            if fp.dirty {
                out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
                return Ok(());
            }
            match fp.live_runner.as_ref().and_then(Weak::upgrade) {
                Some(r) => r,
                None => {
                    out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
                    return Ok(());
                }
            }
        };
        live.evict_if_owner(vcpu, &state);
        let fp = state.fp.lock().unwrap_or_else(|e| e.into_inner());
        out[..FpState::SIZE].copy_from_slice(&fp.cached.to_le_bytes());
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
        let mut guard = state.fp.lock().unwrap_or_else(|e| e.into_inner());
        guard.cached = fp;
        guard.dirty = true;
        guard.live_runner = None;
        state.live_runner_id.store(0, Ordering::Release);
        state.fp_dirty.store(true, Ordering::Release);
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

    #[test]
    fn pick_nth_cpu_in_mask_handles_sparse_multiword_and_empty_masks() {
        assert_eq!(pick_nth_cpu_in_mask(&[], 0), None);
        assert_eq!(pick_nth_cpu_in_mask(&[0, 0], 0), None);
        assert_eq!(pick_nth_cpu_in_mask(&[1u64 << 3], 0), Some(3));
        assert_eq!(pick_nth_cpu_in_mask(&[1u64 << 3], 1), None);

        // Sparse CPUs across 3 64-bit words: 2, 5, 65, 130.
        let sparse = [(1u64 << 2) | (1u64 << 5), 1u64 << 1, 1u64 << 2];
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 0), Some(2));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 1), Some(5));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 2), Some(65));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 3), Some(130));
        assert_eq!(pick_nth_cpu_in_mask(&sparse, 4), None);
    }
}
