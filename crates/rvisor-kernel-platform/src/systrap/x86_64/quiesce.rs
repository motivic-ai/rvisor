//! Kernel-verified stub-thread stop proof (`SeccompTrapPlatform::quiesce`, #417).
//!
//! Because `VcpuShm` is writable by guest code, observing `STATE_STUB_EXIT` or
//! `STATE_STUB_READY` in shared memory does not prove that a stub vCPU thread has
//! actually stopped executing guest instructions. `quiesce(space)` leases every live
//! vCPU thread in `space`, clears `spin_hint`, and proves from kernel-maintained
//! `/proc/<pid>/task/<tid>/{status,syscall}` state that every live vCPU thread is
//! simultaneously blocked indefinitely in the stub's `FUTEX_WAIT` syscall
//! (`nr = SYS_futex(202)`, `arg0 = &slot.state`, `arg1 = FUTEX_WAIT(0)`,
//! `arg3 = NULL(0)`, `pc = stub_base + stub_vcpu_futex_ret_offset()`).
//!
//! For multi-vCPU spaces (`leases.len() > 1`), Pass 2 re-reads `status` for every
//! slot after Pass 1 finishes across all slots and requires `State: S` with identical
//! `(voluntary_ctxt_switches, nonvoluntary_ctxt_switches)`, defeating two-thread
//! tag-team wake/sleep bypasses. Any thread that fails to park within
//! [`QUIESCE_DEADLINE_NS`] triggers fail-closed `SIGKILL` + reap and returns
//! `Err(PlatformError::Backend(Errno::EIO.raw()))`.

use core::mem::offset_of;
use core::sync::atomic::Ordering;
use std::io::ErrorKind;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{PlatformError, SpaceId};

use super::super::common::monotonic_nanos;
use super::abi::{
    STUB_CODE_OFFSET, VCPU_SHM_OFFSET, VCPU_SHM_STRIDE, VcpuShm, stub_vcpu_futex_ret_offset,
};
use super::platform::SeccompTrapPlatform;
use super::stub::{StubProcess, ThreadLease};

/// Linux x86-64 `SYS_futex` syscall number.
pub(super) const SYS_FUTEX_X86_64: u64 = 202;
/// `FUTEX_WAIT` operation value (`0`) passed in `arg1` by `.Lst_cmd_futex_loop`.
pub(super) const FUTEX_WAIT_OP: u64 = 0;
/// Bounded deadline (100 ms) for an honest stub thread to finish exiting and enter
/// `SYS_futex(FUTEX_WAIT)`.
const QUIESCE_DEADLINE_NS: u64 = 100_000_000;
/// Timeout per `pool_cv` wait while acquiring all thread leases.
const LEASE_WAIT: Duration = Duration::from_millis(10);

/// Parsed fields of Linux `/proc/<pid>/task/<tid>/syscall` for a blocked thread.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ProcSyscall {
    pub(super) nr: u64,
    pub(super) arg0: u64,
    pub(super) arg1: u64,
    pub(super) arg3: u64,
    pub(super) pc: u64,
}

/// Parsed fields of Linux `/proc/<pid>/task/<tid>/status` used to verify uninterrupted sleep.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ProcStatus {
    pub(super) state: u8,
    pub(super) voluntary_ctxt_switches: u64,
    pub(super) nonvoluntary_ctxt_switches: u64,
}

impl ProcStatus {
    #[inline]
    pub(super) fn ctxt_switches(self) -> (u64, u64) {
        (
            self.voluntary_ctxt_switches,
            self.nonvoluntary_ctxt_switches,
        )
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum SlotProbe {
    Parked((u64, u64)),
    NotParked,
    Exited,
    Unreadable,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum StatusProbe {
    Ok(ProcStatus),
    Exited,
    Unreadable,
}

fn parse_hex_u64(tok: &str) -> Option<u64> {
    let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

/// Parse Linux `/proc/<pid>/task/<tid>/syscall`. Returns `None` when the thread is
/// `"running"` or the text is malformed/truncated.
pub(super) fn parse_proc_syscall(contents: &str) -> Option<ProcSyscall> {
    let trimmed = contents.trim();
    if trimmed.is_empty() || trimmed == "running" {
        return None;
    }
    let mut parts = trimmed.split_whitespace();
    let nr = parts.next()?.parse::<u64>().ok()?;
    let arg0 = parse_hex_u64(parts.next()?)?;
    let arg1 = parse_hex_u64(parts.next()?)?;
    let _arg2 = parse_hex_u64(parts.next()?)?;
    let arg3 = parse_hex_u64(parts.next()?)?;
    let _arg4 = parse_hex_u64(parts.next()?)?;
    let _arg5 = parse_hex_u64(parts.next()?)?;
    let _sp = parse_hex_u64(parts.next()?)?;
    let pc = parse_hex_u64(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    Some(ProcSyscall {
        nr,
        arg0,
        arg1,
        arg3,
        pc,
    })
}

/// Parse `State`, `voluntary_ctxt_switches`, and `nonvoluntary_ctxt_switches` from
/// Linux `/proc/<pid>/task/<tid>/status`.
pub(super) fn parse_proc_status(contents: &str) -> Option<ProcStatus> {
    let mut state = None;
    let mut voluntary = None;
    let mut nonvoluntary = None;
    for line in contents.lines() {
        if let Some(rest) = line.strip_prefix("State:") {
            state = rest.trim_start().as_bytes().first().copied();
        } else if let Some(rest) = line.strip_prefix("voluntary_ctxt_switches:") {
            voluntary = rest.trim().parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("nonvoluntary_ctxt_switches:") {
            nonvoluntary = rest.trim().parse::<u64>().ok();
        }
        if state.is_some() && voluntary.is_some() && nonvoluntary.is_some() {
            break;
        }
    }
    Some(ProcStatus {
        state: state?,
        voluntary_ctxt_switches: voluntary?,
        nonvoluntary_ctxt_switches: nonvoluntary?,
    })
}

pub(super) fn read_slot_status(pid: i32, tid: i32) -> StatusProbe {
    let path = format!("/proc/{pid}/task/{tid}/status");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e)
            if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(Errno::ESRCH.raw()) =>
        {
            return StatusProbe::Exited;
        }
        Err(_) => return StatusProbe::Unreadable,
    };
    match parse_proc_status(&text) {
        Some(st) => StatusProbe::Ok(st),
        None => StatusProbe::Unreadable,
    }
}

fn probe_slot_parked(pid: i32, tid: i32, expected_uaddr: u64, expected_pc: u64) -> SlotProbe {
    let s1 = match read_slot_status(pid, tid) {
        StatusProbe::Ok(st) => st,
        StatusProbe::Exited => return SlotProbe::Exited,
        StatusProbe::Unreadable => return SlotProbe::Unreadable,
    };
    if s1.state != b'S' {
        return SlotProbe::NotParked;
    }

    let syscall_path = format!("/proc/{pid}/task/{tid}/syscall");
    let syscall_text = match std::fs::read_to_string(&syscall_path) {
        Ok(t) => t,
        Err(e)
            if e.kind() == ErrorKind::NotFound || e.raw_os_error() == Some(Errno::ESRCH.raw()) =>
        {
            return SlotProbe::Exited;
        }
        Err(_) => return SlotProbe::Unreadable,
    };
    let Some(sc) = parse_proc_syscall(&syscall_text) else {
        return SlotProbe::NotParked;
    };
    if sc.nr != SYS_FUTEX_X86_64
        || sc.arg0 != expected_uaddr
        || sc.arg1 != FUTEX_WAIT_OP
        || sc.arg3 != 0
        || sc.pc != expected_pc
    {
        return SlotProbe::NotParked;
    }

    // Confirm uninterrupted sleep across the `/proc/.../syscall` read: zero context
    // switches between `s1` and `s2` with `State: S` at both ends proves the thread
    // never woke up and remains blocked indefinitely in `FUTEX_WAIT(..., NULL)`.
    let s2 = match read_slot_status(pid, tid) {
        StatusProbe::Ok(st) => st,
        StatusProbe::Exited => return SlotProbe::Exited,
        StatusProbe::Unreadable => return SlotProbe::Unreadable,
    };
    if s2.state != b'S' || s2.ctxt_switches() != s1.ctxt_switches() {
        return SlotProbe::NotParked;
    }
    SlotProbe::Parked(s1.ctxt_switches())
}

/// RAII guard that holds `ThreadPool::creating = true` so no new vCPU thread can be
/// cloned while `quiesce()` is leasing and verifying all existing threads.
struct CreatingGuard<'a>(&'a StubProcess);

impl Drop for CreatingGuard<'_> {
    fn drop(&mut self) {
        self.0.lock_pool().creating = false;
        self.0.wake_waiters();
    }
}

/// Acquire `ThreadPool::creating` (preventing concurrent thread creation and serialising
/// concurrent `quiesce()` calls) and then lease every created vCPU thread in strictly
/// ascending slot order (`0..threads`) so no deadlock is possible.
fn acquire_all_leases(
    stub: &StubProcess,
) -> Result<(CreatingGuard<'_>, Vec<ThreadLease<'_>>), PlatformError> {
    {
        let mut pool = stub.lock_pool();
        loop {
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if !pool.creating {
                pool.creating = true;
                break;
            }
            stub.waiters.fetch_add(1, Ordering::SeqCst);
            pool = stub
                .pool_cv
                .wait_timeout(pool, LEASE_WAIT)
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .0;
            stub.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let creating_guard = CreatingGuard(stub);

    let count = stub.threads.load(Ordering::Acquire);
    let mut leases = Vec::with_capacity(count as usize);
    for slot in 0..count {
        let Some(t) = stub.thread(slot) else {
            continue;
        };
        loop {
            if stub.is_fenced() {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            if let Some(lease) = stub.try_lease(t) {
                leases.push(lease);
                break;
            }
            let pool = stub.lock_pool();
            stub.waiters.fetch_add(1, Ordering::SeqCst);
            if t.busy.load(Ordering::SeqCst) {
                let (pool, _) = stub
                    .pool_cv
                    .wait_timeout(pool, LEASE_WAIT)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                drop(pool);
            } else {
                drop(pool);
            }
            stub.waiters.fetch_sub(1, Ordering::SeqCst);
        }
    }
    Ok((creating_guard, leases))
}

impl SeccompTrapPlatform {
    /// Prove from the Linux kernel that every vCPU thread of `space` is simultaneously
    /// blocked indefinitely in `SYS_futex(FUTEX_WAIT, &slot.state, _, NULL)` at the
    /// stub's command-loop wait PC.
    ///
    /// Fails closed: if any thread fails to park within [`QUIESCE_DEADLINE_NS`] (for
    /// example, a hostile guest forged `STATE_STUB_EXIT`, invoked a timed `FUTEX_WAIT`,
    /// or used two threads to tag-team wake each other), immediately `SIGKILL`s and reaps
    /// the stub process and returns `Err(PlatformError::Backend(Errno::EIO.raw()))`.
    pub fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if stub.proc_dead() || stub.poll_stub_exited() {
            stub.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }
        stub.ensure_slot0_ready()?;

        let (_creating_guard, leases) = acquire_all_leases(&stub)?;

        // Disable userspace spinning on every leased slot so honest threads enter `SYS_futex`.
        let mut prev_spin_hints = Vec::with_capacity(leases.len());
        for lease in &leases {
            prev_spin_hints.push(lease.thread.spin_hint().swap(0, Ordering::Release));
        }

        let expected_pc = stub.stub_base + STUB_CODE_OFFSET + stub_vcpu_futex_ret_offset();
        let mut observed_ctxt = vec![(0u64, 0u64); leases.len()];
        let start_ns = monotonic_nanos();
        let mut attempt = 0u32;

        loop {
            if stub.proc_dead() || stub.poll_stub_exited() {
                stub.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Pass 1: verify each slot is sleeping continuously across its
            // `/proc/<pid>/task/<tid>/syscall` check and record its context-switch counts.
            let mut all_parked = true;
            for (i, lease) in leases.iter().enumerate() {
                let t = lease.thread;
                let expected_uaddr = stub.stub_base
                    + VCPU_SHM_OFFSET
                    + u64::from(t.slot) * VCPU_SHM_STRIDE
                    + offset_of!(VcpuShm, state) as u64;
                match probe_slot_parked(stub.pid, t.tid, expected_uaddr, expected_pc) {
                    SlotProbe::Parked(ctxt) => observed_ctxt[i] = ctxt,
                    SlotProbe::NotParked => {
                        all_parked = false;
                        break;
                    }
                    SlotProbe::Exited => {
                        stub.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                    }
                    SlotProbe::Unreadable => {
                        stub.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::EIO.raw()));
                    }
                }
            }

            // Pass 2 (multi-vCPU): verify every slot still has `State: S` and identical
            // context-switch counts AFTER Pass 1 completed on all slots, proving all N
            // vCPU threads were simultaneously parked at the midpoint.
            if all_parked && leases.len() > 1 {
                for (i, lease) in leases.iter().enumerate() {
                    match read_slot_status(stub.pid, lease.thread.tid) {
                        StatusProbe::Ok(st)
                            if st.state == b'S' && st.ctxt_switches() == observed_ctxt[i] => {}
                        StatusProbe::Ok(_) => {
                            all_parked = false;
                            break;
                        }
                        StatusProbe::Exited => {
                            stub.terminate_and_reap();
                            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                        }
                        StatusProbe::Unreadable => {
                            stub.terminate_and_reap();
                            return Err(PlatformError::Backend(Errno::EIO.raw()));
                        }
                    }
                }
            }

            if all_parked {
                for (lease, prev) in leases.iter().zip(prev_spin_hints) {
                    lease.thread.spin_hint().store(prev, Ordering::Release);
                }
                return Ok(());
            }

            if monotonic_nanos().saturating_sub(start_ns) >= QUIESCE_DEADLINE_NS {
                stub.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }

            attempt = attempt.saturating_add(1);
            if attempt <= 8 {
                std::thread::yield_now();
            } else if attempt <= 64 {
                std::thread::sleep(Duration::from_micros(50));
            } else {
                std::thread::sleep(Duration::from_micros(250));
            }
        }
    }
}

#[cfg(test)]
#[path = "quiesce_test.rs"]
mod tests;
