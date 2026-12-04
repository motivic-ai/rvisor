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

mod ctrl;
mod platform;
mod runner;
mod stub;
#[cfg(test)]
mod tests;

pub use platform::PtracePlatform;

use core::arch::asm;
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::OnceLock;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGCHLD, SIGURG};
use rvisor_kernel_core::PlatformError;
#[cfg(doc)]
use rvisor_kernel_core::{Platform, SpaceId};

use crate::sys;

/// Linux `NT_ARM_SYSTEM_CALL` ptrace regset (`uapi/linux/elf.h`), writing a 4-byte
/// `int` to `pt_regs->syscallno` (writing `-1` clears `in_syscall(regs)` without
/// altering `x8`).
pub(super) const NT_ARM_SYSTEM_CALL: usize = 0x404;

/// Signal bit OR'd into `WSTOPSIG` by Linux when `PTRACE_O_TRACESYSGOOD` is set.
pub(super) const SYSCALL_STOP_BIT: i32 = 0x80;

/// Signal used by [`PtracePlatform::kick`] to interrupt a running stub thread.
///
/// Default disposition is ignore (`SIGCHLD`), and `ptrace` always intercepts it
/// before delivery when unmasked.
pub(super) const SIG_KICK: i32 = SIGCHLD;

/// Signal used by the arm64 `PTRACE_SYSEMU` `x7` clobber workaround to force a
/// signal-delivery-stop right after syscall entry (before the next guest insn).
///
/// Distinct from [`SIG_KICK`] so concurrent kicks and `x7` workarounds never collide.
pub(super) const SIG_X7_WORKAROUND: i32 = SIGURG;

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

pub(super) fn platform_err_to_errno(err: PlatformError) -> i32 {
    match err {
        PlatformError::Backend(e) => e,
        PlatformError::OutOfMemory => Errno::ENOMEM.raw(),
        PlatformError::InvalidArgument | PlatformError::InvalidAddress => Errno::EINVAL.raw(),
        PlatformError::Unsupported => Errno::EOPNOTSUPP.raw(),
    }
}

pub(super) fn errno_to_platform(errno: i32) -> PlatformError {
    match errno {
        e if e == Errno::ENOMEM.raw() => PlatformError::OutOfMemory,
        e if e == Errno::EINVAL.raw() => PlatformError::InvalidArgument,
        e if e == Errno::ENOSYS.raw() => PlatformError::Unsupported,
        other => PlatformError::Backend(other),
    }
}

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
pub(super) fn pick_nth_cpu_in_mask(allowed: &[u64], pick: usize) -> Option<usize> {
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
pub(super) fn coschedule_tracer_and_tracee(tracee_tid: i32) {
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

pub(super) fn handoff_spin_ticks() -> u64 {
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
pub(super) struct SpinBackoff {
    skip: AtomicU32,
    level: AtomicU32,
}

impl SpinBackoff {
    #[inline]
    pub(super) fn try_spin(&self) -> bool {
        let skip = self.skip.load(Ordering::Relaxed);
        if skip == 0 {
            return true;
        }
        self.skip.store(skip - 1, Ordering::Relaxed);
        false
    }

    #[inline]
    pub(super) fn hit(&self) {
        if self.level.load(Ordering::Relaxed) != 0 {
            self.level.store(0, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(super) fn miss(&self) {
        let level = (self.level.load(Ordering::Relaxed) + 1).min(SPIN_MAX_LEVEL);
        self.level.store(level, Ordering::Relaxed);
        self.skip.store((1 << level) - 1, Ordering::Relaxed);
    }
}

/// Thread-local (non-atomic) counterpart to [`SpinBackoff`] for dedicated peer threads
/// (`ctrl_thread_entry` and `exec_runner_main`).
#[derive(Default)]
pub(super) struct LocalSpinBackoff {
    skip: u32,
    level: u32,
}

impl LocalSpinBackoff {
    #[inline]
    pub(super) fn try_spin(&mut self) -> bool {
        if self.skip == 0 {
            return true;
        }
        self.skip -= 1;
        false
    }

    #[inline]
    pub(super) fn hit(&mut self) {
        self.level = 0;
    }

    #[inline]
    pub(super) fn miss(&mut self) {
        self.level = (self.level + 1).min(SPIN_MAX_LEVEL);
        self.skip = (1 << self.level) - 1;
    }
}

#[inline]
pub(super) fn next_seq(seq: u32) -> u32 {
    seq.wrapping_add(1) & SEQ_MASK
}

#[inline]
pub(super) fn publish_seq(state: &AtomicU32, next: u32) {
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
pub(super) fn wait_for_seq(state: &AtomicU32, target: u32, spin_ticks: u64) -> bool {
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
