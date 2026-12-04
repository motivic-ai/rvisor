use core::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use rvisor_kernel_abi::signal::SIGKILL;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Task, WaitQueue};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

use crate::clock::{ClockId, Deadline};
use crate::restart::{RESTART_FLAG_ACTIVE, RestartKind};
use crate::wait::{SleepResult, WaitKind, WaitResult, WaitTicket};
use crate::wait_queue::WakeKind;

use super::{TASK_FLAG_STOP_REQUESTED, TaskTables};

impl TaskTables {
    // =========================================================================
    // 3. Stop-the-World Coordination & Narrow Two-Kind Wait Interface (R4)
    // =========================================================================

    /// Broadcast a stop-the-world request across the [`QuiescenceDomain`](rvisor_kernel_table::QuiescenceDomain) and
    /// immediately wake every task blocked in [`WaitKind::Interruptible`].
    ///
    /// Tasks blocked in [`WaitKind::Short`] are **not** aborted and will finish
    /// their short wait before parking at a safe point.
    pub fn request_stop_all(&self) {
        self.quiescence().request_park_all();
        self.waiters.wake_all_interruptible_for_stop();
        self.notify_stw_progress();
    }

    /// Clear a global stop-the-world request and wake all parked threads.
    pub fn unpark_all(&self) {
        self.quiescence().unpark_all();
    }

    /// Wait until every registered thread (excluding `caller`, if supplied) has
    /// parked at a safe point, up to `timeout`.
    ///
    /// Returns `false` if any thread (for example one in [`WaitKind::Short`])
    /// did not park before `timeout` elapsed.
    pub fn wait_all_parked(&self, caller: Option<&RegisteredThread>, timeout: Duration) -> bool {
        self.quiescence().wait_all_parked(caller, timeout)
    }

    /// Request a single task to stop (e.g. `ptrace` / targeted stop) and wake it
    /// if currently blocked in [`WaitKind::Interruptible`].
    pub fn request_task_stop(&self, task: Handle<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.state_flags
                .fetch_or(TASK_FLAG_STOP_REQUESTED, Ordering::AcqRel);
        }
        let _ = self.waiters.wake_stop_task(task);
    }

    /// Clear a per-task stop request flag.
    pub fn clear_task_stop(&self, task: Handle<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.state_flags
                .fetch_and(!TASK_FLAG_STOP_REQUESTED, Ordering::AcqRel);
        }
        self.notify_stw_progress();
    }

    /// Returns `true` if a per-task stop request is set on `task`.
    #[inline]
    pub fn is_task_stop_requested(&self, task: Handle<Task>) -> bool {
        self.task_atomics
            .get_guarded(&self.tasks, task)
            .is_some_and(|a| {
                (a.state_flags.load(Ordering::Acquire) & TASK_FLAG_STOP_REQUESTED) != 0
            })
    }

    /// Capture a [`WaitTicket`] before testing a condition or attaching to a
    /// [`WaitQueue`].
    #[inline]
    pub fn prepare_wait(&self, task: Handle<Task>) -> WaitTicket {
        self.waiters.prepare_wait(task)
    }

    /// Wake `task` explicitly (e.g. completion of a pager fetch for [`WaitKind::Short`]
    /// or an external readiness event).
    #[inline]
    pub fn wake_task(&self, task: Handle<Task>) -> bool {
        self.waiters.wake_event(task)
    }

    /// Block the calling task thread under the narrow two-kind wait interface.
    ///
    /// - Goes offline for quiescence via `RegisteredThread::go_offline()`
    ///   (panicking if any kernel lock guard is held!) while keeping
    ///   `PrivateOwner<Task>` (`OwnershipState::Running`).
    /// - [`WaitKind::Interruptible`]: returns early with
    ///   [`WaitResult::InterruptedByStop`] or [`WaitResult::InterruptedBySignal`].
    /// - [`WaitKind::Short`]: ignores stop-the-world requests and pending signals
    ///   until woken (or optional `deadline` expires).
    pub fn wait_with_ticket(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: WaitTicket,
        kind: WaitKind,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        self.wait_inner(owner, thread, Some(ticket), kind, deadline)
    }

    /// Wait for `deadline` alone: no wake-up ends this wait, only what interrupts `kind`.
    /// Past the deadline it is the stop and signal check of [`Self::wait_with_ticket`].
    pub fn wait_for_deadline(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        kind: WaitKind,
        deadline: Deadline,
    ) -> WaitResult {
        self.wait_inner(owner, thread, None, kind, Some(deadline))
    }

    /// Wait while stopped (job-control or ptrace stop) until woken by an explicit
    /// event (`SIGCONT` ending the group stop, `PTRACE_CONT`, `PTRACE_DETACH`),
    /// a stop-the-world / task-stop request, `SIGKILL`, or thread-group exit
    /// (or an optional `deadline`).
    ///
    /// Unlike [`Self::wait_with_ticket`] with [`WaitKind::Interruptible`], ordinary
    /// catchable signals (including a pending caught, unblocked `SIGCONT`) and
    /// redundant `SIGSTOP` do **not** interrupt this wait. The caller can therefore
    /// leave the task's real `blocked_mask` untouched for the entire stop.
    pub fn wait_while_stopped_with_ticket(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: WaitTicket,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("wait_while_stopped_with_ticket called on stale task");
        let tg = meta.thread_group;
        let domain = Arc::clone(thread.domain());

        self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                Some(ticket),
                WaitKind::Interruptible,
                deadline,
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || {
                    self.pending_signals_for_handles(task, tg).contains(SIGKILL)
                        || self.is_group_exiting(tg)
                },
            )
        })
    }

    fn wait_inner(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        ticket: Option<WaitTicket>,
        kind: WaitKind,
        deadline: Option<Deadline>,
    ) -> WaitResult {
        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("wait_with_ticket called on stale task");
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let domain = Arc::clone(thread.domain());

        self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                ticket,
                kind,
                deadline,
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
            )
        })
    }

    /// Convenience helper: attach a `WakeKind::Task` entry to `queue`, wait
    /// until `is_ready()` returns `true` (or interrupted / timed out), and
    /// always detach the [`WaitEntry`](rvisor_kernel_core::kind::WaitEntry) before returning.
    #[allow(clippy::too_many_arguments)]
    pub fn wait_on_queue(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        queue: Handle<WaitQueue>,
        interest_mask: u32,
        flags: u32,
        kind: WaitKind,
        deadline: Option<Deadline>,
        mut is_ready: impl FnMut() -> bool,
    ) -> Result<WaitResult, HostError> {
        let task = owner.handle();
        let entry =
            self.wait_table
                .attach(queue, WakeKind::Task { task }, interest_mask, flags, thread)?;

        let result = loop {
            let ticket = self.prepare_wait(task);
            if is_ready() {
                break WaitResult::Woken;
            }
            match self.wait_with_ticket(owner, thread, ticket, kind, deadline) {
                WaitResult::Woken => {
                    if is_ready() {
                        break WaitResult::Woken;
                    }
                }
                other => break other,
            }
        };

        let _ = self.wait_table.detach(queue, entry, thread);
        Ok(result)
    }

    /// Perform an absolute-deadline interruptible sleep on `deadline`, saving
    /// the absolute expiry in the task's [`RestartRecord`](crate::RestartRecord) before blocking.
    ///
    /// - If the task already has an armed deadline in its [`RestartRecord`](crate::RestartRecord)
    ///   (resuming after a transparent stop-the-world pause), pass `reuse_saved = true`
    ///   (or call [`Self::sleep_interruptible_resumable`]) so the original
    ///   absolute deadline is reused without drift.
    /// - On normal expiry (`remaining_nanos == 0`), clears the restart record
    ///   and returns [`SleepResult::Completed`].
    /// - On stop-the-world interruption, preserves the armed absolute deadline
    ///   in [`RestartRecord`](crate::RestartRecord) and returns [`SleepResult::InterruptedByStop`].
    /// - On signal interruption, computes exact `remaining_nanos` from
    ///   `deadline.expiry_nanos.saturating_sub(deadline.clock.now_nanos())` and
    ///   returns [`SleepResult::InterruptedBySignal`].
    pub fn sleep_interruptible(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        deadline: Deadline,
        syscall_nr: u64,
    ) -> SleepResult {
        self.sleep_interruptible_inner(owner, thread, deadline, syscall_nr, false)
    }

    /// Resumable variant of [`Self::sleep_interruptible`]: if the task's
    /// [`RestartRecord`](crate::RestartRecord) already carries an armed deadline (from a prior
    /// stop-the-world unwind), resumes against that exact stored absolute
    /// deadline instead of computing a new one from `fallback_clock` +
    /// `fallback_duration_nanos`.
    pub fn sleep_interruptible_resumable(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        fallback_clock: ClockId,
        fallback_duration_nanos: u64,
        syscall_nr: u64,
    ) -> SleepResult {
        let deadline = match self.task_restart.get(owner).deadline() {
            Some(existing) if self.task_restart.get(owner).is_active() => existing,
            _ => self
                .clock_rebase
                .deadline_after(fallback_clock, fallback_duration_nanos),
        };
        self.sleep_interruptible_inner(owner, thread, deadline, syscall_nr, true)
    }

    fn sleep_interruptible_inner(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &mut RegisteredThread,
        deadline: Deadline,
        syscall_nr: u64,
        preserve_existing_args: bool,
    ) -> SleepResult {
        // Persist absolute expiry in the task's RestartRecord BEFORE blocking.
        {
            let rec = self.task_restart.get_mut(owner);
            if !preserve_existing_args || !rec.is_active() {
                rec.arm(syscall_nr, RestartKind::RestartBlock, 0);
            } else {
                rec.flags |= RESTART_FLAG_ACTIVE;
            }
            rec.set_deadline(deadline);
        }

        let task = owner.handle();
        let meta = self
            .task_meta(thread, task)
            .expect("sleep_interruptible called on stale task");
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let domain = Arc::clone(thread.domain());

        let outcome = self.off_cpu(task, || {
            self.waiters.block_wait(
                owner,
                thread,
                None,
                WaitKind::Interruptible,
                Some(deadline),
                &self.clock_rebase,
                || {
                    domain.is_park_requested()
                        || self.is_stw_active()
                        || self.is_task_stop_requested(task)
                },
                || self.has_deliverable_signal_fast(task, tg, blocked) || self.is_group_exiting(tg),
            )
        });

        match outcome {
            WaitResult::TimedOut | WaitResult::Woken => {
                self.task_restart.get_mut(owner).clear();
                SleepResult::Completed
            }
            WaitResult::InterruptedByStop => {
                let rec = self.task_restart.get_mut(owner);
                rec.restart_kind = RestartKind::StopTheWorld.to_u32();
                rec.set_bypass_seccomp(true);
                SleepResult::InterruptedByStop {
                    remaining_nanos: self.clock_rebase.remaining_nanos(deadline),
                }
            }
            WaitResult::InterruptedBySignal => SleepResult::InterruptedBySignal {
                remaining_nanos: self.clock_rebase.remaining_nanos(deadline),
            },
        }
    }
}
