//! Tracer/tracee CPU affinity co-scheduling helpers.

use core::cell::Cell;
use core::sync::atomic::{AtomicUsize, Ordering};
use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use crate::sys::{self, SYS_GETTID};

const SYS_SCHED_SETAFFINITY: usize = 203;
const SYS_SCHED_GETAFFINITY: usize = 204;

pub(super) const MAX_CPUS: usize = 1024;
pub(super) type CpuMask = [u64; MAX_CPUS / 64];

pub(super) fn get_affinity_mask(tid: i32) -> Option<CpuMask> {
    let mut mask: CpuMask = [0u64; MAX_CPUS / 64];
    // SAFETY: `mask` is a valid writable 128-byte Linux `cpu_set_t` buffer.
    sys::decode_ret(unsafe {
        sys::syscall3(
            SYS_SCHED_GETAFFINITY,
            tid as usize,
            core::mem::size_of::<CpuMask>(),
            mask.as_mut_ptr() as usize,
        )
    })
    .ok()
    .map(|_| mask)
}

fn set_affinity_mask(tid: i32, mask: &CpuMask) -> bool {
    // SAFETY: `mask` is a valid 128-byte Linux `cpu_set_t` buffer.
    sys::decode_ret(unsafe {
        sys::syscall3(
            SYS_SCHED_SETAFFINITY,
            tid as usize,
            core::mem::size_of_val(mask),
            mask.as_ptr() as usize,
        )
    })
    .is_ok()
}

pub(super) fn count_cpus_in_mask(mask: &CpuMask) -> usize {
    mask.iter().map(|w| w.count_ones() as usize).sum()
}

pub(super) fn pick_nth_cpu_in_mask(mask: &CpuMask, slot: usize) -> Option<u32> {
    let count = count_cpus_in_mask(mask);
    if count == 0 {
        return None;
    }
    let mut rem = slot % count;
    for (word_idx, &word) in mask.iter().enumerate() {
        let ones = word.count_ones() as usize;
        if rem < ones {
            let mut w = word;
            for _ in 0..rem {
                w &= w - 1;
            }
            return Some((word_idx * 64 + w.trailing_zeros() as usize) as u32);
        }
        rem -= ones;
    }
    None
}

/// Best-effort single-CPU affinity hint for a thread so tracer, traced vCPU,
/// and stub MM thread co-schedule on the same core without cross-CPU wakeup
/// IPIs or cross-CCD socketpair RPCs.
///
/// Returns `true` only when `sched_setaffinity(2)` succeeds.
pub(super) fn pin_tid_to_cpu(tid: i32, cpu: u32) -> bool {
    let idx = cpu as usize;
    if idx >= MAX_CPUS {
        return false;
    }
    let mut mask: CpuMask = [0u64; MAX_CPUS / 64];
    mask[idx / 64] = 1u64 << (idx % 64);
    set_affinity_mask(tid, &mask)
}

struct ThreadPinState {
    orig_mask: CpuMask,
    pinned_cpu: u32,
    refs: usize,
}

static TRACER_PINS: OnceLock<Mutex<HashMap<i32, ThreadPinState>>> = OnceLock::new();
static COSCHED_RR: AtomicUsize = AtomicUsize::new(0);

struct ThreadPinExitGuard {
    tid: Cell<i32>,
}

impl Drop for ThreadPinExitGuard {
    fn drop(&mut self) {
        let tid = self.tid.get();
        if tid != 0
            && let Some(map) = TRACER_PINS.get()
        {
            let mut guard = map
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(&tid);
        }
    }
}

thread_local! {
    static THREAD_PIN_EXIT: ThreadPinExitGuard = const { ThreadPinExitGuard { tid: Cell::new(0) } };
}

/// Ref-counted, restore-on-drop CPU pin for a tracer thread (`owner_tid`).
///
/// Acquired lazily on first vCPU attach (never in `new_address_space` or
/// `new_vcpu`) so child threads spawned after space creation inherit the
/// caller's original affinity mask, and restored when the last vCPU owned by
/// `owner_tid` is dropped.
pub(super) struct TracerCpuPin {
    owner_tid: i32,
    pub(super) cpu: u32,
    restore_on_drop: bool,
}

impl TracerCpuPin {
    /// Acquire a co-scheduling CPU pin for `owner_tid` (must be called on
    /// `owner_tid` itself).
    pub(super) fn acquire(owner_tid: i32) -> Option<Self> {
        if THREAD_PIN_EXIT.try_with(|g| g.tid.set(owner_tid)).is_err() {
            return None;
        }
        let map = TRACER_PINS.get_or_init(|| Mutex::new(HashMap::new()));
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&owner_tid) {
            entry.refs += 1;
            return Some(Self {
                owner_tid,
                cpu: entry.pinned_cpu,
                restore_on_drop: true,
            });
        }
        let orig_mask = get_affinity_mask(0)?;
        let count = count_cpus_in_mask(&orig_mask);
        if count == 0 {
            return None;
        }
        if count == 1 {
            let cpu = pick_nth_cpu_in_mask(&orig_mask, 0)?;
            return Some(Self {
                owner_tid: 0,
                cpu,
                restore_on_drop: false,
            });
        }
        let slot = COSCHED_RR.fetch_add(1, Ordering::Relaxed);
        let cpu = pick_nth_cpu_in_mask(&orig_mask, slot)?;
        if !pin_tid_to_cpu(0, cpu) {
            return None;
        }
        guard.insert(
            owner_tid,
            ThreadPinState {
                orig_mask,
                pinned_cpu: cpu,
                refs: 1,
            },
        );
        Some(Self {
            owner_tid,
            cpu,
            restore_on_drop: true,
        })
    }
}

impl Drop for TracerCpuPin {
    fn drop(&mut self) {
        if !self.restore_on_drop {
            return;
        }
        let Some(map) = TRACER_PINS.get() else {
            return;
        };
        let mut guard = map
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = guard.get_mut(&self.owner_tid) {
            entry.refs -= 1;
            if entry.refs == 0
                && let Some(state) = guard.remove(&self.owner_tid)
            {
                // SAFETY: `gettid(2)` has no arguments or memory effects.
                let caller_tid = unsafe { sys::syscall0(SYS_GETTID) as i32 };
                let target_tid = if caller_tid == self.owner_tid {
                    0
                } else {
                    self.owner_tid
                };
                // Hold `TRACER_PINS` across `sched_setaffinity` so a concurrently
                // exiting `owner_tid` blocks in `THREAD_PIN_EXIT::drop` before
                // reaching `SYS_exit`, preventing TID reuse.
                let _ = set_affinity_mask(target_tid, &state.orig_mask);
            }
        }
    }
}
