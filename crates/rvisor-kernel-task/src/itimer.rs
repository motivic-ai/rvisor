//! Per-process interval timers (`setitimer`, `getitimer`, `alarm`).
//!
//! Expiries are absolute and live in a thread-group column, so a snapshot or a
//! stop-the-world pause never stretches them: `ITIMER_REAL` counts guest
//! monotonic time (rebased on restore), `ITIMER_VIRTUAL` the group's user time
//! and `ITIMER_PROF` its total CPU time. A timer fires from a task of its own
//! group at a safe point ([`TaskTables::fire_due_itimers`]); something that can
//! kick a running vCPU must call that task back by the wall-clock time
//! [`TaskTables::itimer_check_at`] reports, and blocking waits wake by then on
//! their own.

use core::sync::atomic::{AtomicU64, Ordering};

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SIGALRM, SIGPROF, SIGVTALRM, SigInfo};
use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_table::{Handle, RegisteredThread, define_atomic_row};

use crate::clock::ClockId;
use crate::tables::TaskTables;

pub const ITIMER_REAL: u32 = 0;
pub const ITIMER_VIRTUAL: u32 = 1;
pub const ITIMER_PROF: u32 = 2;

define_atomic_row! {
    /// Armed expiry (`0` = disarmed) and reload interval of each timer (48 bytes).
    #[derive(Debug)]
    pub struct GroupItimers {
        pub real_expiry: AtomicU64,
        pub real_interval: AtomicU64,
        pub virt_expiry: AtomicU64,
        pub virt_interval: AtomicU64,
        pub prof_expiry: AtomicU64,
        pub prof_interval: AtomicU64,
    }
}

/// Remaining time and interval of one timer, in nanoseconds.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct ItimerValue {
    pub value_ns: u64,
    pub interval_ns: u64,
}

impl GroupItimers {
    #[inline]
    fn is_armed(&self) -> bool {
        (self.real_expiry.load(Ordering::Relaxed)
            | self.virt_expiry.load(Ordering::Relaxed)
            | self.prof_expiry.load(Ordering::Relaxed))
            != 0
    }

    fn slots(&self, which: u32) -> (&AtomicU64, &AtomicU64) {
        match which {
            ITIMER_REAL => (&self.real_expiry, &self.real_interval),
            ITIMER_VIRTUAL => (&self.virt_expiry, &self.virt_interval),
            _ => (&self.prof_expiry, &self.prof_interval),
        }
    }
}

const fn signal_of(which: u32) -> i32 {
    match which {
        ITIMER_REAL => SIGALRM,
        ITIMER_VIRTUAL => SIGVTALRM,
        _ => SIGPROF,
    }
}

impl TaskTables {
    /// Current reading of the clock `which` counts.
    fn itimer_now(&self, tg: Handle<ThreadGroup>, which: u32) -> u64 {
        match which {
            ITIMER_REAL => self.now_nanos(ClockId::Monotonic),
            ITIMER_VIRTUAL => self.group_cpu_times(tg).user_ns,
            _ => self.group_cpu_times(tg).total_ns,
        }
    }

    /// `getitimer`: time left on `which` (a pending timer never reads as zero) and its interval.
    pub fn itimer(&self, tg: Handle<ThreadGroup>, which: u32) -> Result<ItimerValue, Errno> {
        if which > ITIMER_PROF {
            return Err(Errno::EINVAL);
        }
        let t = self
            .tg_itimers
            .get_guarded(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        let (expiry, interval) = t.slots(which);
        let expiry = expiry.load(Ordering::Acquire);
        let value_ns = if expiry == 0 {
            0
        } else {
            expiry.saturating_sub(self.itimer_now(tg, which)).max(1_000)
        };
        Ok(ItimerValue {
            value_ns,
            interval_ns: interval.load(Ordering::Acquire),
        })
    }

    /// `setitimer`: arm `which` to expire `new.value_ns` from now (`0` disarms), returning the old setting.
    pub fn set_itimer(
        &self,
        tg: Handle<ThreadGroup>,
        which: u32,
        new: ItimerValue,
    ) -> Result<ItimerValue, Errno> {
        let old = self.itimer(tg, which)?;
        let t = self
            .tg_itimers
            .get_guarded(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        let (expiry, interval) = t.slots(which);
        let next = if new.value_ns == 0 {
            0
        } else {
            self.itimer_now(tg, which)
                .saturating_add(new.value_ns)
                .max(1)
        };
        interval.store(
            if next == 0 { 0 } else { new.interval_ns },
            Ordering::Release,
        );
        expiry.store(next, Ordering::Release);
        Ok(old)
    }

    /// Queue the signal of every expired timer of `tg` and reload or disarm it.
    /// Call from a task of `tg` at a safe point; returns whether any fired.
    pub fn fire_due_itimers(&self, tg: Handle<ThreadGroup>, thread: &RegisteredThread) -> bool {
        let Some(t) = self.tg_itimers.get_guarded(&self.thread_groups, tg) else {
            return false;
        };
        if !t.is_armed() {
            return false;
        }
        let mut fired = false;
        for which in [ITIMER_REAL, ITIMER_VIRTUAL, ITIMER_PROF] {
            let (expiry, interval) = t.slots(which);
            let due = expiry.load(Ordering::Acquire);
            if due == 0 {
                continue;
            }
            let now = self.itimer_now(tg, which);
            if now < due {
                continue;
            }
            let period = interval.load(Ordering::Acquire);
            let next = if period == 0 {
                0
            } else {
                due + period * ((now - due) / period + 1)
            };
            if expiry
                .compare_exchange(due, next, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
            {
                continue;
            }
            let info = SigInfo {
                code: SI_KERNEL,
                ..SigInfo::default()
            };
            let _ = self.queue_group_signal(tg, signal_of(which), info, thread);
            fired = true;
        }
        fired
    }

    /// Guest monotonic time by which a task of `tg` must run [`Self::fire_due_itimers`],
    /// or `None` if no timer is armed. CPU-time timers report the earliest moment
    /// they could expire (one thread running flat out).
    pub fn itimer_check_at(&self, tg: Handle<ThreadGroup>) -> Option<u64> {
        let t = self.tg_itimers.get_guarded(&self.thread_groups, tg)?;
        if !t.is_armed() {
            return None;
        }
        let mono = self.now_nanos(ClockId::Monotonic);
        [ITIMER_REAL, ITIMER_VIRTUAL, ITIMER_PROF]
            .into_iter()
            .filter_map(|which| {
                let due = t.slots(which).0.load(Ordering::Acquire);
                (due != 0).then(|| {
                    if which == ITIMER_REAL {
                        due
                    } else {
                        mono.saturating_add(due.saturating_sub(self.itimer_now(tg, which)))
                    }
                })
            })
            .min()
    }
}
