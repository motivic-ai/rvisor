//! Per-task CPU-time accounting (`CLOCK_*_CPUTIME_ID`, `getrusage`, `times`).
//!
//! A task's CPU time is wall time spent neither blocked nor parked; its user
//! time is the part spent inside `Platform::run`. Each is one atomic word that
//! only the task's own host thread writes: while the clock runs it holds
//! `now - accumulated` (tag bit 1), so readers on other threads see the
//! in-flight time without a lock; while stopped it holds the accumulated value.
//! Exited threads fold into their thread group, reaped children into the parent.
//!
//! Once a ticker calls [`TaskTables::tick_cpu_clock`] every tick, user time is
//! read from that coarse clock, so entering and leaving `Platform::run` costs two
//! atomic loads instead of two host clock reads; like Linux tick accounting, each
//! run is charged the ticks that fell inside it, which is right on average.

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, define_atomic_row};

use crate::tables::TaskTables;

const VALUE_MASK: u64 = u64::MAX >> 1;

static USER_TIME_ACCOUNTING: AtomicBool = AtomicBool::new(true);

/// Turn the per-syscall user-time accounting of [`TaskTables::in_user_mode`] off
/// or on, process-wide. Only the `cputime_accounting` benchmark turns it off.
pub fn set_user_time_accounting(on: bool) {
    USER_TIME_ACCOUNTING.store(on, Ordering::Relaxed);
}

define_atomic_row! {
    /// CPU-time words of one task (16 bytes).
    #[derive(Debug)]
    pub struct TaskCpuTime {
        pub total: AtomicU64,
        pub user: AtomicU64,
    }
}

define_atomic_row! {
    /// CPU time of a thread group's exited threads and reaped children (32 bytes).
    #[derive(Debug)]
    pub struct GroupCpuTime {
        pub dead_total: AtomicU64,
        pub dead_user: AtomicU64,
        pub children_total: AtomicU64,
        pub children_user: AtomicU64,
    }
}

/// User and total (user + system) CPU nanoseconds.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub struct CpuTimes {
    pub user_ns: u64,
    pub total_ns: u64,
}

impl CpuTimes {
    #[inline]
    pub const fn system_ns(self) -> u64 {
        self.total_ns.saturating_sub(self.user_ns)
    }

    #[inline]
    const fn add(self, other: Self) -> Self {
        Self {
            user_ns: self.user_ns.saturating_add(other.user_ns),
            total_ns: self.total_ns.saturating_add(other.total_ns),
        }
    }
}

#[inline]
fn read_word(word: u64, now: u64) -> u64 {
    if word & 1 != 0 {
        now.wrapping_sub(word >> 1) & VALUE_MASK
    } else {
        word >> 1
    }
}

#[inline]
fn start_word(w: &AtomicU64, now: u64) {
    let word = w.load(Ordering::Relaxed);
    if word & 1 == 0 {
        w.store((now.wrapping_sub(word >> 1) << 1) | 1, Ordering::Release);
    }
}

#[inline]
fn stop_word(w: &AtomicU64, now: u64) {
    let word = w.load(Ordering::Relaxed);
    if word & 1 != 0 {
        w.store(read_word(word, now) << 1, Ordering::Release);
    }
}

#[inline]
fn now() -> u64 {
    host().monotonic_nanos()
}

impl TaskTables {
    /// Switch user-time accounting to the coarse clock; call before any task runs,
    /// then [`Self::tick_cpu_clock`] every tick.
    pub fn enable_coarse_cpu_clock(&self) {
        self.coarse_clock.store(now().max(1), Ordering::Relaxed);
    }

    /// Back to host clock reads (no ticker after all); call before any task runs.
    pub fn disable_coarse_cpu_clock(&self) {
        self.coarse_clock.store(0, Ordering::Relaxed);
    }

    /// Advance the coarse clock to the host clock.
    pub fn tick_cpu_clock(&self) {
        self.coarse_clock.fetch_max(now(), Ordering::Relaxed);
    }

    #[inline]
    fn user_now(&self) -> u64 {
        match self.coarse_clock.load(Ordering::Relaxed) {
            0 => now(),
            c => c,
        }
    }

    /// Start `task`'s CPU clock (it is runnable). Called only by the task's own thread.
    pub fn cpu_clock_start(&self, task: Handle<Task>) {
        if let Some(c) = self.task_cpu.get_guarded(&self.tasks, task) {
            let t = now();
            if self.coarse_clock.load(Ordering::Relaxed) != 0 {
                self.coarse_clock.fetch_max(t, Ordering::Relaxed);
            }
            start_word(&c.total, t);
        }
    }

    /// Stop `task`'s CPU clock (it blocks or parks). Called only by the task's own thread.
    pub fn cpu_clock_stop(&self, task: Handle<Task>) {
        if let Some(c) = self.task_cpu.get_guarded(&self.tasks, task) {
            stop_word(&c.total, now());
        }
    }

    /// Run `f` (a blocking wait) with `task`'s CPU clock stopped.
    #[inline]
    pub(crate) fn off_cpu<R>(&self, task: Handle<Task>, f: impl FnOnce() -> R) -> R {
        self.cpu_clock_stop(task);
        let r = f();
        self.cpu_clock_start(task);
        r
    }

    /// Account `f` (`Platform::run`) as user time of `task`.
    #[inline]
    pub fn in_user_mode<R>(&self, task: Handle<Task>, f: impl FnOnce() -> R) -> R {
        if !USER_TIME_ACCOUNTING.load(Ordering::Relaxed) {
            return f();
        }
        let Some(c) = self.task_cpu.get_guarded(&self.tasks, task) else {
            return f();
        };
        start_word(&c.user, self.user_now());
        let r = f();
        stop_word(&c.user, self.user_now());
        r
    }

    /// CPU time of one task so far.
    pub fn task_cpu_times(&self, task: Handle<Task>) -> CpuTimes {
        let (t, u) = (now(), self.user_now());
        self.task_cpu
            .get_guarded(&self.tasks, task)
            .map_or(CpuTimes::default(), |c| {
                let total_ns = read_word(c.total.load(Ordering::Acquire), t);
                CpuTimes {
                    user_ns: read_word(c.user.load(Ordering::Acquire), u).min(total_ns),
                    total_ns,
                }
            })
    }

    /// CPU time of every thread of `tg`, live and exited. Exiting threads fold into
    /// the dead sum under the same lock that unlinks them, so no thread counts twice.
    pub fn group_cpu_times(&self, tg: Handle<ThreadGroup>) -> CpuTimes {
        let Some(tg_guard) = self.tg_signal_lock.read(&self.thread_groups, tg) else {
            return CpuTimes::default();
        };
        let mut sum =
            self.tg_cpu
                .get_guarded(&self.thread_groups, tg)
                .map_or(CpuTimes::default(), |g| CpuTimes {
                    user_ns: g.dead_user.load(Ordering::Acquire),
                    total_ns: g.dead_total.load(Ordering::Acquire),
                });
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            sum = sum.add(self.task_cpu_times(cur));
            cur = self
                .task_tg_links
                .try_read(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
        }
        sum
    }

    /// CPU time of `tg`'s reaped children (and, through them, their descendants).
    pub fn children_cpu_times(&self, tg: Handle<ThreadGroup>) -> CpuTimes {
        self.tg_cpu
            .get_guarded(&self.thread_groups, tg)
            .map_or(CpuTimes::default(), |g| CpuTimes {
                user_ns: g.children_user.load(Ordering::Acquire),
                total_ns: g.children_total.load(Ordering::Acquire),
            })
    }

    /// Fold an exiting task's CPU time into its thread group (call with the
    /// group's `ThreadGroupSignal` lock held for writing, as the task is unlinked).
    pub(crate) fn retire_task_cpu(&self, task: Handle<Task>, tg: Handle<ThreadGroup>) {
        let t = self.task_cpu_times(task);
        if let Some(g) = self.tg_cpu.get_guarded(&self.thread_groups, tg) {
            g.dead_total.fetch_add(t.total_ns, Ordering::AcqRel);
            g.dead_user.fetch_add(t.user_ns, Ordering::AcqRel);
        }
    }

    /// Charge a reaped zombie `child` (all threads exited) to `parent`; returns the
    /// child's own plus its children's time, which is what `wait4` reports.
    pub(crate) fn reap_child_cpu(
        &self,
        parent: Handle<ThreadGroup>,
        child: Handle<ThreadGroup>,
    ) -> CpuTimes {
        let t = self
            .group_cpu_times(child)
            .add(self.children_cpu_times(child));
        if let Some(g) = self.tg_cpu.get_guarded(&self.thread_groups, parent) {
            g.children_total.fetch_add(t.total_ns, Ordering::AcqRel);
            g.children_user.fetch_add(t.user_ns, Ordering::AcqRel);
        }
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_word_tracks_elapsed_and_survives_wrapping() {
        let w = AtomicU64::new(0);
        start_word(&w, 1_000);
        assert_eq!(read_word(w.load(Ordering::Relaxed), 1_250), 250);
        stop_word(&w, 1_300);
        assert_eq!(read_word(w.load(Ordering::Relaxed), 9_999), 300);
        // A restored task resumes on a host whose clock is below its accumulated time.
        start_word(&w, 10);
        assert_eq!(read_word(w.load(Ordering::Relaxed), 15), 305);
        stop_word(&w, 20);
        assert_eq!(read_word(w.load(Ordering::Relaxed), 0), 310);
    }

    #[test]
    fn start_and_stop_are_idempotent() {
        let w = AtomicU64::new(0);
        start_word(&w, 100);
        start_word(&w, 500);
        stop_word(&w, 600);
        stop_word(&w, 900);
        assert_eq!(read_word(w.load(Ordering::Relaxed), 1_000), 500);
    }
}
