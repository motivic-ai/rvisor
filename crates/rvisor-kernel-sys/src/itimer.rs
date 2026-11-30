//! Kernel ticker: the coarse CPU clock and interval timers (`setitimer`, `alarm`).
//!
//! Every [`TICK`] it advances the coarse clock user time is read from. Timer
//! expiries are absolute and live in the task tables, so it keeps no deadline of
//! its own: each round it fires what is due, kicks the vCPUs of a group it
//! signalled, and sleeps until the next tick or the earliest check time of the
//! groups it watches. Its host thread comes from the [`TaskSpawner`] when the
//! [`Kernel`] is made and ends with it.
//!
//! [`TaskSpawner`]: crate::TaskSpawner
//! [`Kernel`]: crate::Kernel

use std::collections::HashSet;
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::Duration;

use rvisor_kernel_core::kind::ThreadGroup;
use rvisor_kernel_table::Handle;
use rvisor_kernel_task::{ClockId, TaskTables};

use crate::process::VcpuRegistry;

/// Coarse CPU clock period, `USER_HZ` as on Linux and gVisor.
const TICK: Duration = Duration::from_millis(10);

/// Retry interval while a stop-the-world pause is in progress.
const STW_RETRY: Duration = Duration::from_millis(2);

#[derive(Default)]
struct State {
    watched: HashSet<Handle<ThreadGroup>>,
    generation: u64,
    stop: bool,
}

#[derive(Default)]
pub(crate) struct ItimerTicker {
    state: Mutex<State>,
    cv: Condvar,
}

impl ItimerTicker {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// `tg` has an armed timer.
    pub(crate) fn watch(&self, tg: Handle<ThreadGroup>) {
        let mut s = self.lock();
        s.watched.insert(tg);
        s.generation += 1;
        drop(s);
        self.cv.notify_one();
    }

    /// Make [`Self::run`] return.
    pub(crate) fn shutdown(&self) {
        self.lock().stop = true;
        self.cv.notify_one();
    }

    pub(crate) fn run(&self, tasks: &TaskTables, vcpus: &VcpuRegistry) {
        let mut s = self.lock();
        while !s.stop {
            let generation = s.generation;
            let groups: Vec<_> = s.watched.iter().copied().collect();
            drop(s);
            tasks.tick_cpu_clock();

            let mut disarmed = Vec::new();
            let mut wait = TICK;
            if !groups.is_empty() {
                let thread = tasks.quiescence().register();
                if thread.is_park_requested() {
                    wait = STW_RETRY;
                } else {
                    let mut next = u64::MAX;
                    for tg in groups {
                        if tasks.fire_due_itimers(tg, &thread) {
                            vcpus.kick_thread_group(tasks, tg);
                        }
                        match tasks.itimer_check_at(tg) {
                            Some(at) => next = next.min(at),
                            None => disarmed.push(tg),
                        }
                    }
                    let now = tasks.now_nanos(ClockId::Monotonic);
                    wait = wait.min(Duration::from_nanos(next.saturating_sub(now)));
                }
            }

            s = self.lock();
            if s.generation != generation {
                continue;
            }
            for tg in disarmed {
                s.watched.remove(&tg);
            }
            if s.stop {
                break;
            }
            s = self
                .cv
                .wait_timeout(s, wait)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}
