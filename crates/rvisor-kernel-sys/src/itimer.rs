//! Host thread that fires interval timers (`setitimer`, `alarm`).
//!
//! Expiries are absolute and live in the task tables, so the ticker keeps no
//! deadline of its own: every round it fires what is due, kicks the vCPUs of a
//! group it signalled, and sleeps until the earliest check time of the groups
//! it watches. It starts with the first armed timer and stops with the [`Kernel`].
//!
//! [`Kernel`]: crate::Kernel

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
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
    stop: bool,
    thread: Option<JoinHandle<()>>,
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

    /// `tg` has an armed timer: fire it when it is due.
    pub(crate) fn watch(
        self: &Arc<Self>,
        tasks: &Arc<TaskTables>,
        vcpus: &Arc<VcpuRegistry>,
        tg: Handle<ThreadGroup>,
    ) {
        let mut s = self.lock();
        if s.stop {
            return;
        }
        s.watched.insert(tg);
        s.generation += 1;
        if s.thread.is_none() {
            let (me, tasks, vcpus) = (Arc::clone(self), Arc::clone(tasks), Arc::clone(vcpus));
            s.thread = std::thread::Builder::new()
                .name("rvisor-itimer".into())
                .spawn(move || me.run(&tasks, &vcpus))
                .ok();
        }
        drop(s);
        self.cv.notify_one();
    }

    /// Stop and join the ticker thread.
    pub(crate) fn shutdown(&self) {
        let thread = {
            let mut s = self.lock();
            s.stop = true;
            s.thread.take()
        };
        self.cv.notify_one();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }

    fn run(&self, tasks: &TaskTables, vcpus: &VcpuRegistry) {
        let mut s = self.lock();
        while !s.stop {
            let generation = s.generation;
            let groups: Vec<_> = s.watched.iter().copied().collect();
            drop(s);

            let mut disarmed = Vec::new();
            let wait = if groups.is_empty() {
                None
            } else if tasks.is_stw_active() {
                Some(STW_RETRY)
            } else {
                let thread = tasks.quiescence().register();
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
                (next != u64::MAX).then(|| {
                    Duration::from_nanos(next.saturating_sub(tasks.now_nanos(ClockId::Monotonic)))
                })
            };

            s = self.lock();
            if s.generation != generation {
                continue;
            }
            for tg in disarmed {
                s.watched.remove(&tg);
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
