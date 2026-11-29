//! Interval-timer ticker (`setitimer`, `alarm`).
//!
//! Expiries are absolute and live in the task tables, so the ticker keeps no
//! deadline of its own: every round it fires what is due, kicks the vCPUs of a
//! group it signalled, and sleeps until the earliest check time of the groups
//! it watches. Its host thread comes from the [`TaskSpawner`] the first time a
//! timer is armed and ends with the [`Kernel`].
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

/// Retry interval while a stop-the-world pause is in progress.
const STW_RETRY: Duration = Duration::from_millis(2);

#[derive(Default)]
struct State {
    watched: HashSet<Handle<ThreadGroup>>,
    generation: u64,
    started: bool,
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

    /// `tg` has an armed timer. Returns `true` once, when the caller must start
    /// a host thread running [`Self::run`].
    pub(crate) fn watch(&self, tg: Handle<ThreadGroup>) -> bool {
        let mut s = self.lock();
        if s.stop {
            return false;
        }
        s.watched.insert(tg);
        s.generation += 1;
        let start = !s.started;
        s.started = true;
        drop(s);
        self.cv.notify_one();
        start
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

            let mut disarmed = Vec::new();
            let mut wait = None;
            if !groups.is_empty() {
                let thread = tasks.quiescence().register();
                if thread.is_park_requested() {
                    wait = Some(STW_RETRY);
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
                    if next != u64::MAX {
                        let now = tasks.now_nanos(ClockId::Monotonic);
                        wait = Some(Duration::from_nanos(next.saturating_sub(now)));
                    }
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
            s = match wait {
                Some(d) => {
                    self.cv
                        .wait_timeout(s, d)
                        .unwrap_or_else(|e| e.into_inner())
                        .0
                }
                None => self.cv.wait(s).unwrap_or_else(|e| e.into_inner()),
            };
        }
    }
}
