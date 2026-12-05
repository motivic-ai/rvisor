//! Kernel-verified quiescence proof for arm64 [`SeccompTrapPlatform`] (`#417`).
//!
//! Because `VcpuShm::hdr.state` lives in guest-writable shared memory, a
//! `Platform::run` return reports only what the vCPU thread wrote and does not
//! prove that guest code stopped executing. Before stop-the-world snapshot
//! capture reads guest memory, [`StubProcess::quiesce`] proves from
//! kernel-maintained `/proc/<tid>/{status,syscall}` state that every live vCPU
//! thread in the stub is simultaneously blocked indefinitely in the stub's
//! `FUTEX_WAIT` syscall (`nr = SYS_futex`, `arg0 = &slot_shm.state`,
//! `arg1 = FUTEX_WAIT`, `arg3 = NULL`, `pc = __rvisor_arm64_stub_vcpu_futex_ret`).
//!
//! If any thread fails to park within [`INTERNAL_RPC_TIMEOUT_NS`] (for example a
//! hostile guest that forged `STATE_STUB_EXIT` while continuing to execute, or
//! two threads trying to tag-team wake each other), the stub is killed and
//! reaped fail-closed with `PlatformError::Backend(EIO)`.

use core::sync::atomic::Ordering;
use std::io::ErrorKind;
use std::time::Duration;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_core::PlatformError;

use super::super::common::{FUTEX_WAIT, INTERNAL_RPC_TIMEOUT_NS, STATE_STUB_DEAD, monotonic_nanos};
use super::abi::{SLOT_SHM_OFFSET, SLOT_SHM_STRIDE};
use super::bpf::stub_vcpu_futex_ret_offset;
use super::stub::{Slot, StubProcess};
use crate::sys;

/// Parsed fields of Linux `/proc/<tid>/syscall` for a blocked thread.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) struct ProcSyscall {
    pub(super) nr: u64,
    pub(super) arg0: u64,
    pub(super) arg1: u64,
    pub(super) arg3: u64,
    pub(super) pc: u64,
}

/// Parsed fields of Linux `/proc/<tid>/status` used to verify uninterrupted sleep.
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
enum StatusProbe {
    Ok(ProcStatus),
    Exited,
    Unreadable,
}

fn parse_hex_u64(tok: &str) -> Option<u64> {
    let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))?;
    u64::from_str_radix(hex, 16).ok()
}

/// Parse Linux `/proc/<tid>/syscall`. Returns `None` when the thread is `running`
/// or the text is malformed/truncated.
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

/// Parse `State`, `voluntary_ctxt_switches`, and `nonvoluntary_ctxt_switches`
/// from Linux `/proc/<tid>/status`.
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

fn read_slot_status(slot: &Slot) -> StatusProbe {
    if slot.exited() {
        return StatusProbe::Exited;
    }
    let text = match std::fs::read_to_string(format!("/proc/{}/status", slot.tid)) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return if slot.exited() {
                StatusProbe::Exited
            } else {
                StatusProbe::Unreadable
            };
        }
        Err(_) => return StatusProbe::Unreadable,
    };
    if slot.exited() {
        return StatusProbe::Exited;
    }
    match parse_proc_status(&text) {
        Some(st) => StatusProbe::Ok(st),
        None => StatusProbe::Unreadable,
    }
}

fn probe_slot_parked(slot: &Slot, expected_shm_addr: u64, expected_pc: u64) -> SlotProbe {
    let s1 = match read_slot_status(slot) {
        StatusProbe::Ok(st) => st,
        StatusProbe::Exited => return SlotProbe::Exited,
        StatusProbe::Unreadable => return SlotProbe::Unreadable,
    };
    if s1.state != b'S' {
        return SlotProbe::NotParked;
    }

    let syscall_text = match std::fs::read_to_string(format!("/proc/{}/syscall", slot.tid)) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => {
            return if slot.exited() {
                SlotProbe::Exited
            } else {
                SlotProbe::Unreadable
            };
        }
        Err(_) => return SlotProbe::Unreadable,
    };
    if slot.exited() {
        return SlotProbe::Exited;
    }
    let Some(sc) = parse_proc_syscall(&syscall_text) else {
        return SlotProbe::NotParked;
    };
    if sc.nr != sys::SYS_FUTEX as u64
        || sc.arg0 != expected_shm_addr
        || sc.arg1 != FUTEX_WAIT as u64
        || sc.arg3 != 0
        || sc.pc != expected_pc
    {
        return SlotProbe::NotParked;
    }

    // Confirm uninterrupted sleep across the `/proc/<tid>/syscall` read: zero
    // context switches between `s1` and `s2` with `State: S` at both ends
    // guarantees the thread never woke up and remains blocked in `FUTEX_WAIT`.
    let s2 = match read_slot_status(slot) {
        StatusProbe::Ok(st) => st,
        StatusProbe::Exited => return SlotProbe::Exited,
        StatusProbe::Unreadable => return SlotProbe::Unreadable,
    };
    if s2.state != b'S' || s2.ctxt_switches() != s1.ctxt_switches() {
        return SlotProbe::NotParked;
    }
    SlotProbe::Parked(s1.ctxt_switches())
}

impl StubProcess {
    /// Prove from kernel `/proc/<tid>/{status,syscall}` state that every live
    /// vCPU thread in this stub is simultaneously blocked indefinitely in
    /// `SYS_futex(&slot_shm.state, FUTEX_WAIT, _, NULL)` at the stub's command
    /// loop wait site.
    pub(super) fn quiesce(&self) -> Result<(), PlatformError> {
        self.quiesce_with_timeout(INTERNAL_RPC_TIMEOUT_NS)
    }

    pub(super) fn quiesce_with_timeout(&self, timeout_ns: u64) -> Result<(), PlatformError> {
        if self.is_fenced() {
            return Err(PlatformError::Backend(Errno::EBUSY.raw()));
        }
        if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD || self.poll_stub_exited()
        {
            self.terminate_and_reap();
            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
        }

        let slots = self.all_slots();
        if slots.is_empty() {
            // `slot0_pending` (if set) has never been resumed via `CMD_RESUME`,
            // so zero guest code has ever executed in this stub.
            return Ok(());
        }

        // Lock every slot's `run` mutex in ascending `slot.index` order without
        // blocking on an in-flight `run()`, and verify every `run_gen` is even.
        let mut guards = Vec::with_capacity(slots.len());
        for slot in &slots {
            let guard = match slot.run.try_lock() {
                Ok(g) => g,
                Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
            };
            if (self.slot_run_gen(slot.index).load(Ordering::Acquire) & 1) != 0 {
                return Err(PlatformError::Backend(Errno::EBUSY.raw()));
            }
            guards.push(guard);
        }

        // Clear stub-RO `spin_hint` on every slot so any honest vCPU thread
        // spinning in `.Lst_arm64_cmd_spin_outer` drops into `FUTEX_WAIT` promptly.
        for slot in &slots {
            self.slot_spin_hint(slot.index).store(0, Ordering::Release);
        }

        let expected_pc = self.stub_base + stub_vcpu_futex_ret_offset();
        let mut observed_ctxt = vec![(0u64, 0u64); slots.len()];
        let start_ns = monotonic_nanos();
        let mut attempt = 0u32;

        loop {
            if self.global_state().load(Ordering::Acquire) == STATE_STUB_DEAD
                || self.poll_stub_exited()
            {
                drop(guards);
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::ESRCH.raw()));
            }

            // Pass 1: verify each slot is sleeping continuously across its
            // `/proc/<tid>/syscall` check and record its context-switch counts.
            let mut all_parked = true;
            for (i, slot) in slots.iter().enumerate() {
                let shm_addr =
                    self.stub_base + SLOT_SHM_OFFSET + (slot.index as u64) * SLOT_SHM_STRIDE;
                match probe_slot_parked(slot, shm_addr, expected_pc) {
                    SlotProbe::Parked(ctxt) => observed_ctxt[i] = ctxt,
                    SlotProbe::NotParked => {
                        all_parked = false;
                        break;
                    }
                    SlotProbe::Exited => {
                        drop(guards);
                        self.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                    }
                    SlotProbe::Unreadable => {
                        drop(guards);
                        self.terminate_and_reap();
                        return Err(PlatformError::Backend(Errno::EIO.raw()));
                    }
                }
            }

            // Pass 2 (multi-vCPU): verify every slot still has `State: S` and the
            // exact same context-switch counts AFTER Pass 1 completed on all slots.
            // This proves all N vCPU threads were simultaneously blocked in
            // `FUTEX_WAIT(..., NULL)` at the midpoint, defeating two-thread tag-team
            // wake/sleep attacks.
            if all_parked && slots.len() > 1 {
                for (i, slot) in slots.iter().enumerate() {
                    match read_slot_status(slot) {
                        StatusProbe::Ok(st)
                            if st.state == b'S' && st.ctxt_switches() == observed_ctxt[i] => {}
                        StatusProbe::Ok(_) => {
                            all_parked = false;
                            break;
                        }
                        StatusProbe::Exited => {
                            drop(guards);
                            self.terminate_and_reap();
                            return Err(PlatformError::Backend(Errno::ESRCH.raw()));
                        }
                        StatusProbe::Unreadable => {
                            drop(guards);
                            self.terminate_and_reap();
                            return Err(PlatformError::Backend(Errno::EIO.raw()));
                        }
                    }
                }
            }

            if all_parked {
                if self.all_slots().len() != slots.len() {
                    return Err(PlatformError::Backend(Errno::EBUSY.raw()));
                }
                drop(guards);
                return Ok(());
            }

            if monotonic_nanos().saturating_sub(start_ns) >= timeout_ns {
                drop(guards);
                self.terminate_and_reap();
                return Err(PlatformError::Backend(Errno::EIO.raw()));
            }

            attempt = attempt.saturating_add(1);
            if attempt <= 16 {
                std::thread::yield_now();
            } else {
                std::thread::sleep(Duration::from_micros(200));
            }
        }
    }
}

#[cfg(test)]
#[path = "quiesce_test.rs"]
mod tests;
