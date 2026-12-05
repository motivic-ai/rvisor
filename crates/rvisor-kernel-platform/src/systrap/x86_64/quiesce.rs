//! Kernel-verified stub-thread stop proof (`SeccompTrapPlatform::quiesce`, #417).
//!
//! Because `VcpuShm` is writable by guest code, observing `STATE_STUB_EXIT` or
//! `STATE_STUB_READY` in shared memory does not prove that a stub vCPU thread has
//! actually stopped executing guest instructions. `quiesce(space)` leases every live
//! vCPU thread in `space`, clears `spin_hint`, and verifies from the Linux kernel via
//! `/proc/<pid>/task/<tid>/syscall` that each thread is genuinely blocked in
//! `SYS_futex(FUTEX_WAIT, &slot.state, ...)` (or has already exited). Any thread that
//! fails to reach that state within [`QUIESCE_DEADLINE_NS`] triggers fail-closed
//! `SIGKILL` + reap and returns `Err(PlatformError::Backend(Errno::EIO.raw()))`.

use core::mem::offset_of;
use core::sync::atomic::Ordering;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::{PlatformError, SpaceId};

use super::super::common::monotonic_nanos;
use super::abi::{VCPU_SHM_OFFSET, VCPU_SHM_STRIDE, VcpuShm};
use super::platform::SeccompTrapPlatform;
use super::stub::{StubProcess, ThreadLease};

/// Linux x86-64 `SYS_futex` syscall number.
pub(super) const SYS_FUTEX_X86_64: i64 = 202;
/// `FUTEX_WAIT` operation value (`0`) passed in `arg1` by `.Lst_cmd_futex_loop`.
pub(super) const FUTEX_WAIT_OP: u64 = 0;
/// Bounded deadline (100 ms) for an honest stub thread to finish exiting and enter
/// `SYS_futex(FUTEX_WAIT)`.
const QUIESCE_DEADLINE_NS: u64 = 100_000_000;
/// Timeout per `pool_cv` wait while acquiring all thread leases.
const LEASE_WAIT: Duration = Duration::from_millis(10);

/// Kernel-reported execution state of one stub vCPU thread parsed from
/// `/proc/<pid>/task/<tid>/syscall`.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum ThreadSyscallState {
    /// Thread is genuinely blocked in `SYS_futex(FUTEX_WAIT, expected_uaddr, ...)`.
    ParkedInFutex,
    /// Thread is currently executing on a CPU (`"running"`).
    Running,
    /// Thread is blocked in a different syscall, or on a different futex address/op.
    OtherSyscall {
        nr: i64,
        arg0: Option<u64>,
        arg1: Option<u64>,
    },
    /// Thread or process has already exited (`ENOENT` / `ESRCH`).
    Exited,
    /// Unparseable `/proc/<pid>/task/<tid>/syscall` output.
    Malformed,
}

fn parse_hex_u64(tok: &str) -> Option<u64> {
    let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

/// Parse the contents of `/proc/<pid>/task/<tid>/syscall` against the expected
/// `VcpuShm::state` user virtual address `expected_uaddr`.
pub(super) fn parse_proc_syscall(contents: &str, expected_uaddr: u64) -> ThreadSyscallState {
    let trimmed = contents.trim();
    if trimmed == "running" {
        return ThreadSyscallState::Running;
    }
    let mut parts = trimmed.split_whitespace();
    let Some(nr_tok) = parts.next() else {
        return ThreadSyscallState::Malformed;
    };
    let Ok(nr) = nr_tok.parse::<i64>() else {
        return ThreadSyscallState::Malformed;
    };
    if nr < 0 {
        return ThreadSyscallState::OtherSyscall {
            nr,
            arg0: None,
            arg1: None,
        };
    }
    let arg0 = parts.next().and_then(parse_hex_u64);
    let arg1 = parts.next().and_then(parse_hex_u64);
    if nr == SYS_FUTEX_X86_64 && arg0 == Some(expected_uaddr) && arg1 == Some(FUTEX_WAIT_OP) {
        ThreadSyscallState::ParkedInFutex
    } else {
        ThreadSyscallState::OtherSyscall { nr, arg0, arg1 }
    }
}

/// Read `/proc/<pid>/task/<tid>/syscall` and classify the thread's kernel-verified state.
fn read_thread_syscall_state(
    pid: i32,
    tid: i32,
    expected_uaddr: u64,
) -> Result<ThreadSyscallState, i32> {
    let path = format!("/proc/{pid}/task/{tid}/syscall");
    match std::fs::read_to_string(&path) {
        Ok(contents) => Ok(parse_proc_syscall(&contents, expected_uaddr)),
        Err(e) => match e.raw_os_error() {
            Some(code) if code == Errno::ENOENT.raw() || code == Errno::ESRCH.raw() => {
                Ok(ThreadSyscallState::Exited)
            }
            Some(code) => Err(code),
            None => Err(Errno::EIO.raw()),
        },
    }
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
    /// Prove from the Linux kernel that every vCPU thread of `space` is genuinely stopped
    /// in `SYS_futex(FUTEX_WAIT)` on its own `VcpuShm::state` word (or has already exited).
    ///
    /// Fails closed: if any thread remains running or blocked in any other syscall/address
    /// past the bounded deadline (for example, a hostile guest forged `STATE_STUB_EXIT` in
    /// guest-writable shared memory and kept executing), immediately `SIGKILL`s and reaps
    /// the stub process and returns `Err(PlatformError::Backend(Errno::EIO.raw()))`.
    pub fn quiesce(&self, space: SpaceId) -> Result<(), PlatformError> {
        let stub = self.get_space(space)?;
        if stub.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        stub.ensure_slot0_ready()?;

        let (_creating_guard, leases) = acquire_all_leases(&stub)?;

        // Disable userspace spinning on every leased slot so threads enter `SYS_futex`.
        let mut prev_spin_hints = Vec::with_capacity(leases.len());
        for lease in &leases {
            prev_spin_hints.push(lease.thread.spin_hint().swap(0, Ordering::Release));
        }

        let deadline_ns = QUIESCE_DEADLINE_NS;
        for lease in &leases {
            let t = lease.thread;
            let expected_uaddr = stub.stub_base
                + VCPU_SHM_OFFSET
                + u64::from(t.slot) * VCPU_SHM_STRIDE
                + offset_of!(VcpuShm, state) as u64;
            let start_ns = monotonic_nanos();
            let mut attempt = 0u32;
            loop {
                match read_thread_syscall_state(stub.pid, t.tid, expected_uaddr) {
                    Ok(ThreadSyscallState::ParkedInFutex | ThreadSyscallState::Exited) => break,
                    Ok(ThreadSyscallState::Running | ThreadSyscallState::OtherSyscall { .. }) => {
                        if monotonic_nanos().saturating_sub(start_ns) >= deadline_ns {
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
                    Ok(ThreadSyscallState::Malformed) | Err(_) => {
                        stub.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::EIO.raw()));
                    }
                }
            }
        }

        for (lease, prev) in leases.iter().zip(prev_spin_hints) {
            lease.thread.spin_hint().store(prev, Ordering::Release);
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "quiesce_test.rs"]
mod tests;
