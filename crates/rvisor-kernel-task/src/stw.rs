//! Stop-The-World (STW) coordinator for snapshots, forks, live moves, and
//! warden upgrades (Package S3).
//!
//! # Guarantees
//! - Concurrent stop requests are serialized via an internal coordinator mutex
//!   (at most one STW pause active at any time).
//! - Two-phase stop ordering: Phase 1 sets global stop-requested state and
//!   `TASK_FLAG_STOP_REQUESTED` on every alive task and waits for all tasks
//!   (including in-flight `WaitKind::Short` waits) to park while non-task
//!   service threads keep running; Phase 2 (for `stop_the_world_with_caller`)
//!   then broadcasts `QuiescenceDomain::request_park_all`, parks all service
//!   threads, and re-verifies no new task appeared before they parked.
//! - Tasks blocked in [`WaitKind::Interruptible`](crate::WaitKind::Interruptible)
//!   are woken immediately so they unwind cleanly (preserving their
//!   [`RestartRecord`](crate::RestartRecord)) and park at their safe point.
//! - Running tasks are kicked via the caller's `kick_vcpu` callback so guest
//!   vCPUs exit to the run loop and park at their safe point.
//! - **Short-wait timeout rule:** tasks in
//!   [`WaitKind::Short`](crate::WaitKind::Short) are NEVER aborted. The
//!   coordinator waits up to `timeout` for them to complete and park; if they
//!   do not finish in time, the coordinator aborts the stop, clears all stop
//!   flags, resumes all already-parked tasks, and returns
//!   `Err(StopWorldError::TimedOut)` while leaving the `Short` wait unharmed.
//! - [`WorldStoppedGuard`] provides safe `ClaimedPrivateGuard` access to every
//!   parked task and guarantees resume on both explicit [`WorldStoppedGuard::resume`]
//!   and `Drop` (panic safety net).

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;

use rvisor_kernel_core::host;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{
    ClaimedPrivateGuard, Handle, OwnershipState, QuiescenceDomain, RegisteredThread,
    held_lock_count,
};

use crate::tables::TaskTables;

#[cfg(test)]
#[path = "../tests/stw/membership.rs"]
mod membership;

/// Maximum poll/re-kick slice in nanoseconds while waiting for tasks to park (2 ms).
const STW_RECHECK_SLICE_NANOS: u64 = 2_000_000;
/// Maximum single wait slice passed to `QuiescenceDomain::wait_all_parked` (1 hour)
/// so huge caller timeouts (including `Duration::MAX`) never overflow `Instant + Duration`.
const MAX_STW_WAIT_SLICE_NANOS: u64 = 3_600 * 1_000_000_000;

/// Error returned by [`StopTheWorldCoordinator::stop_the_world`].
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum StopWorldError {
    /// One or more alive tasks (for example, a task executing a
    /// [`WaitKind::Short`](crate::WaitKind::Short) pager/volume RPC) did not
    /// reach a safe point before `timeout` elapsed.
    ///
    /// The stop attempt has been cleanly rolled back: `TASK_FLAG_STOP_REQUESTED`
    /// has been cleared, all already-parked tasks have been resumed, and any
    /// in-flight `Short` wait continues unharmed.
    TimedOut,
}

impl fmt::Display for StopWorldError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TimedOut => write!(
                f,
                "stop-the-world timed out waiting for all tasks (and short waits) to park"
            ),
        }
    }
}

impl std::error::Error for StopWorldError {}

/// Coordinates clean, deadlock-free stop-the-world pauses across all tasks in a
/// sandbox (Package S3).
#[derive(Debug)]
pub struct StopTheWorldCoordinator {
    /// Serializes concurrent stop requests (held across the lifetime of `WorldStoppedGuard`).
    stw_mutex: Mutex<()>,
    /// Monotonically increasing epoch incremented on every resume.
    resume_epoch: AtomicU64,
    /// Total number of successful stop-the-world pauses achieved.
    stop_count: AtomicU64,
    /// `true` while a [`WorldStoppedGuard`] is currently active.
    world_stopped: AtomicBool,
}

impl Default for StopTheWorldCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl StopTheWorldCoordinator {
    /// Create a new [`StopTheWorldCoordinator`].
    pub const fn new() -> Self {
        Self {
            stw_mutex: Mutex::new(()),
            resume_epoch: AtomicU64::new(0),
            stop_count: AtomicU64::new(0),
            world_stopped: AtomicBool::new(false),
        }
    }

    /// Monotonically increasing epoch incremented on every [`WorldStoppedGuard::resume`]
    /// (or guard drop).
    #[inline]
    pub fn resume_epoch(&self) -> u64 {
        self.resume_epoch.load(Ordering::Acquire)
    }

    /// Number of successful stop-the-world pauses completed by this coordinator.
    #[inline]
    pub fn stop_count(&self) -> u64 {
        self.stop_count.load(Ordering::Acquire)
    }

    /// Returns `true` while the world is currently stopped under a live
    /// [`WorldStoppedGuard`].
    #[inline]
    pub fn is_world_stopped(&self) -> bool {
        self.world_stopped.load(Ordering::Acquire)
    }

    /// Stop every alive task in `tasks` at its safe point (or roll back cleanly
    /// on `timeout`).
    ///
    /// - Serializes concurrent callers (only one stop active at a time).
    /// - Sets global stop-requested state and `TASK_FLAG_STOP_REQUESTED` on
    ///   every alive task.
    /// - Wakes all tasks blocked in `WaitKind::Interruptible` and invokes
    ///   `kick_vcpu(task)` on every running task.
    /// - Waits until EVERY alive task is `OwnershipState::Parked` at its safe
    ///   point and zero tasks are inside `WaitKind::Short`.
    /// - If `timeout` expires before all tasks park (e.g. a long `WaitKind::Short`
    ///   wait), clears stop flags, resumes all already-parked tasks, and returns
    ///   `Err(StopWorldError::TimedOut)` without aborting the `Short` wait.
    /// - A stop that succeeds saw no task created by a task during its scan. A thread that
    ///   is not a task is not parked by this call: the caller keeps such threads from
    ///   creating tasks during the stop and until the guard is dropped.
    pub fn stop_the_world<'a>(
        &'a self,
        tasks: &'a TaskTables,
        quiescence: &'a QuiescenceDomain,
        timeout: Duration,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<WorldStoppedGuard<'a>, StopWorldError> {
        self.stop_the_world_inner(tasks, quiescence, None, timeout, kick_vcpu)
    }

    /// Variant of [`Self::stop_the_world`] that additionally waits for all other
    /// registered non-task service threads on `quiescence` (excluding `caller`,
    /// if provided) to reach [`QuiescenceDomain::wait_all_parked`].
    pub fn stop_the_world_with_caller<'a>(
        &'a self,
        tasks: &'a TaskTables,
        quiescence: &'a QuiescenceDomain,
        caller: Option<&RegisteredThread>,
        timeout: Duration,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<WorldStoppedGuard<'a>, StopWorldError> {
        self.stop_the_world_inner(tasks, quiescence, caller, timeout, kick_vcpu)
    }

    fn stop_the_world_inner<'a>(
        &'a self,
        tasks: &'a TaskTables,
        quiescence: &'a QuiescenceDomain,
        caller: Option<&RegisteredThread>,
        timeout: Duration,
        kick_vcpu: impl Fn(Handle<Task>),
    ) -> Result<WorldStoppedGuard<'a>, StopWorldError> {
        assert_eq!(
            held_lock_count(),
            0,
            "stop_the_world must not be invoked while holding kernel locks"
        );

        // 1. Serialize concurrent STW callers. Recover from mutex poisoning in case
        //    a previous caller panicked while holding `WorldStoppedGuard` (whose
        //    `Drop` already cleanly resumed the world).
        let stw_guard = self.stw_mutex.lock().unwrap_or_else(|e| e.into_inner());
        let start_ns = host().monotonic_nanos();
        let timeout_ns = timeout.as_nanos().min(u64::MAX as u128) as u64;
        let deadline_ns = start_ns.saturating_add(timeout_ns);

        // RAII rollback guard guarantees that a timeout OR a panic inside
        // `kick_vcpu` always clears stop flags and resumes parked tasks instead
        // of leaving the sandbox permanently frozen.
        struct StopRollbackGuard<'a> {
            coord: &'a StopTheWorldCoordinator,
            tasks: &'a TaskTables,
            quiescence: &'a QuiescenceDomain,
            quiescence_parked: bool,
            armed: bool,
        }
        impl Drop for StopRollbackGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.coord
                        .rollback_stop(self.tasks, self.quiescence, self.quiescence_parked);
                }
            }
        }

        // 2. Phase 1 (tasks first): publish global stop-requested state and flag
        //    every alive task WITHOUT calling `quiescence.request_park_all()` yet.
        //    Non-task service threads registered on `quiescence` (such as pager /
        //    I/O completion workers) MUST keep running during Phase 1 so any
        //    in-flight or about-to-enter `WaitKind::Short` wait finishes without
        //    deadlocking against a parked service thread.
        tasks.set_stw_active(true);
        let mut rollback = StopRollbackGuard {
            coord: self,
            tasks,
            quiescence,
            quiescence_parked: false,
            armed: true,
        };

        let initial_alive = tasks.alive_tasks();
        for &task in &initial_alive {
            tasks.request_task_stop(task);
        }

        // 3. Wake all WaitKind::Interruptible waiters + kick all running vCPUs.
        tasks.waiters().wake_all_interruptible_for_stop();
        for &task in &initial_alive {
            if !tasks.waiters().is_parked_for_stop(task) && !tasks.waiters().is_in_short_wait(task)
            {
                kick_vcpu(task);
            }
        }

        // 4. Wait until EVERY alive task has reached its safe point, no task is
        //    in WaitKind::Short, and zero tasks are mid-exit mutating tables.
        //    When `caller` is provided, Phase 2 then parks all non-task
        //    `QuiescenceDomain` threads (now that no sampled task can enter
        //    `WaitKind::Short`) and re-verifies that no new task was spawned
        //    before those service threads parked.
        let parked_tasks = loop {
            // Snapshot progress sequence BEFORE scanning alive tasks and
            // `exiting_in_flight` so progress during the scan wakes immediately
            // without waiting out `STW_RECHECK_SLICE_NANOS`.
            let observed_seq = tasks.stw_progress_seq();
            let created = tasks.tasks_created();
            let alive = tasks.alive_tasks();
            #[cfg(test)]
            membership::after_sample();
            let mut all_parked = true;

            for &task in &alive {
                // Ensure any newly-spawned task also carries TASK_FLAG_STOP_REQUESTED.
                if !tasks.is_task_stop_requested(task) {
                    tasks.request_task_stop(task);
                }

                let is_parked = tasks.waiters().is_parked_for_stop(task)
                    && tasks.ownership_state(task) == Some(OwnershipState::Parked)
                    && !tasks.waiters().is_in_short_wait(task);

                if !is_parked {
                    all_parked = false;
                    if tasks.waiters().is_in_interruptible_wait(task) {
                        let _ = tasks.waiters().wake_stop_task(task);
                    } else if !tasks.waiters().is_in_short_wait(task) {
                        // Re-kick running tasks (closes vCPU entry race and covers newly spawned tasks).
                        kick_vcpu(task);
                    }
                }
            }

            let sample_stopped = all_parked && tasks.exiting_in_flight() == 0;
            if sample_stopped {
                // A sampled parent can publish a child before we observe the parent parked.
                let scan_was_quiet = tasks.tasks_created() == created;
                if let Some(caller_thread) = caller {
                    // Phase 2: the sampled tasks are parked, so none of them can start
                    // a `WaitKind::Short` wait. Now park all `QuiescenceDomain` threads
                    // (and notify `stw_cv` so tasks parked in Phase 1 enter
                    // `RegisteredThread::park_with` and publish `slot.parked`).
                    if !rollback.quiescence_parked {
                        quiescence.request_park_all();
                        rollback.quiescence_parked = true;
                        tasks.notify_stw_progress();
                    }

                    // A task created during the scan may be running unsampled, and only
                    // Phase 1 kicks it; a service thread that creates tasks stops only
                    // here. So after such a scan the threads get one slice to park.
                    let all_threads_parked = loop {
                        let now_ns = host().monotonic_nanos();
                        let rem_ns = deadline_ns.saturating_sub(now_ns);
                        let slice_ns = rem_ns.min(if scan_was_quiet {
                            MAX_STW_WAIT_SLICE_NANOS
                        } else {
                            STW_RECHECK_SLICE_NANOS
                        });
                        if quiescence
                            .wait_all_parked(Some(caller_thread), Duration::from_nanos(slice_ns))
                        {
                            break true;
                        }
                        if !scan_was_quiet || host().monotonic_nanos() >= deadline_ns {
                            break false;
                        }
                    };
                    if all_threads_parked {
                        #[cfg(test)]
                        membership::after_services_parked();
                        // Re-verify that every live task was asked to stop and is
                        // parked, that no exit is in flight, and that no thread
                        // registered since the wait is still running: it can create a
                        // task. The creation count is read last, when a thread that
                        // created one has parked or gone.
                        let created = tasks.tasks_created();
                        let recheck_alive = tasks.alive_tasks();
                        let still_all_parked = recheck_alive.iter().all(|&task| {
                            tasks.is_task_stop_requested(task)
                                && tasks.waiters().is_parked_for_stop(task)
                                && tasks.ownership_state(task) == Some(OwnershipState::Parked)
                                && !tasks.waiters().is_in_short_wait(task)
                        }) && tasks.exiting_in_flight() == 0
                            && {
                                #[cfg(test)]
                                membership::before_final_domain_check();
                                quiescence.wait_all_parked(Some(caller_thread), Duration::ZERO)
                            }
                            && {
                                #[cfg(test)]
                                membership::before_final_count();
                                tasks.tasks_created() == created
                            };
                        if still_all_parked {
                            break recheck_alive;
                        }
                    } else if scan_was_quiet {
                        drop(rollback);
                        drop(stw_guard);
                        return Err(StopWorldError::TimedOut);
                    }
                    // A task that Phase 1 has not stopped exists or may exist: unpark
                    // service threads so it cannot deadlock on a Short wait while we
                    // loop back through Phase 1 to stop it.
                    quiescence.unpark_all();
                    rollback.quiescence_parked = false;
                } else if scan_was_quiet {
                    break alive;
                }
            }

            let now_ns = host().monotonic_nanos();
            if now_ns >= deadline_ns {
                // Short-wait timeout rule: abort stop, clear stop flags, resume
                // already-parked tasks, NEVER abort any Short wait!
                drop(rollback);
                drop(stw_guard);
                return Err(StopWorldError::TimedOut);
            }

            if !sample_stopped {
                let rem_ns = deadline_ns.saturating_sub(now_ns);
                let slice = Duration::from_nanos(rem_ns.min(STW_RECHECK_SLICE_NANOS));
                tasks.wait_stw_progress(observed_seq, slice);
            }
        };

        let quiescence_parked = rollback.quiescence_parked;
        rollback.armed = false;
        self.stop_count.fetch_add(1, Ordering::AcqRel);
        self.world_stopped.store(true, Ordering::Release);

        Ok(WorldStoppedGuard {
            _stw_guard: stw_guard,
            tasks,
            quiescence,
            coord: self,
            parked_tasks,
            quiescence_parked,
            resumed: false,
        })
    }

    fn rollback_stop(
        &self,
        tasks: &TaskTables,
        quiescence: &QuiescenceDomain,
        quiescence_parked: bool,
    ) {
        tasks.clear_all_task_stop_flags();
        tasks.set_stw_active(false);
        if quiescence_parked {
            quiescence.unpark_all();
        }
    }
}

/// RAII proof that every alive task in the sandbox is safely parked at its safe
/// point (`OwnershipState::Parked`) with zero in-flight `WaitKind::Short` waits.
///
/// While held, callers may safely claim and inspect/snapshot any parked task
/// via [`Self::claim_task`]. Calling [`Self::resume`] (or dropping the guard)
/// clears stop-requested state, bumps the coordinator's `resume_epoch`, and
/// wakes all parked tasks so they seamlessly resume via their `RestartRecord`.
pub struct WorldStoppedGuard<'a> {
    _stw_guard: MutexGuard<'a, ()>,
    tasks: &'a TaskTables,
    quiescence: &'a QuiescenceDomain,
    coord: &'a StopTheWorldCoordinator,
    parked_tasks: Vec<Handle<Task>>,
    quiescence_parked: bool,
    resumed: bool,
}

impl<'a> WorldStoppedGuard<'a> {
    /// Slice of all alive task handles parked under this stop-the-world guard.
    #[inline]
    pub fn parked_tasks(&self) -> &[Handle<Task>] {
        &self.parked_tasks
    }

    /// Number of alive tasks parked under this guard.
    #[inline]
    pub fn parked_count(&self) -> usize {
        self.parked_tasks.len()
    }

    /// Underlying [`TaskTables`].
    #[inline]
    pub fn tasks(&self) -> &'a TaskTables {
        self.tasks
    }

    /// Claim exclusive access to a parked task's private columns (registers,
    /// FP state, `RestartRecord`, `TaskPrivateState`) for snapshotting or
    /// inspection.
    ///
    /// The returned [`ClaimedPrivateGuard`] borrows `&self`, statically
    /// ensuring all claims drop before [`Self::resume`] or guard drop!
    #[inline]
    pub fn claim_task(&self, task: Handle<Task>) -> Option<ClaimedPrivateGuard<'_, Task>> {
        self.tasks.try_claim_task(task)
    }

    /// Current resume epoch of the owning coordinator.
    #[inline]
    pub fn resume_epoch(&self) -> u64 {
        self.coord.resume_epoch()
    }

    /// Explicitly resume the world: clears `TASK_FLAG_STOP_REQUESTED` on all
    /// tasks, clears global stop state, increments the coordinator's
    /// `resume_epoch`, and wakes all parked tasks.
    ///
    /// Returns the new `resume_epoch`.
    pub fn resume(mut self) -> u64 {
        self.finish_resume()
    }

    fn finish_resume(&mut self) -> u64 {
        if self.resumed {
            return self.coord.resume_epoch();
        }
        self.resumed = true;
        self.coord.world_stopped.store(false, Ordering::Release);
        self.tasks.clear_all_task_stop_flags();
        self.tasks.set_stw_active(false);
        let new_epoch = self.coord.resume_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        if self.quiescence_parked {
            self.quiescence.unpark_all();
        }
        new_epoch
    }
}

impl Drop for WorldStoppedGuard<'_> {
    fn drop(&mut self) {
        let _ = self.finish_resume();
    }
}
