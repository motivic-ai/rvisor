use core::sync::atomic::Ordering;

use rvisor_kernel_abi::signal::{SA_NOCLDSTOP, SIGCHLD};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{
    DeferredList, GlobalWriteGuard, Handle, ReadLockToken, RegisteredThread,
};

use crate::tables::{
    GROUP_STOP_COUNT_SHIFT, GROUP_STOP_DEQUEUED, GROUP_STOPPED, TASK_STOP_PENDING, TaskTables,
};

use super::{
    CLD_CONTINUED, CLD_STOPPED, GroupStop, PROC_STATE_ALIVE, WAIT_EVENT_CONTINUED,
    WAIT_EVENT_STOPPED, make_sigchld_info,
};

impl TaskTables {
    /// Record a job-control stop on `tg` (e.g., `SIGSTOP`/`SIGTSTP`), setting
    /// `WAIT_EVENT_STOPPED`, waking parent's `child_wait_queue`, and queuing
    /// `SIGCHLD` to parent (unless parent's `SIGCHLD` action sets `SA_NOCLDSTOP`).
    /// Does nothing when `tg` is already stopped.
    pub fn notify_group_stopped(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        thread: &RegisteredThread,
    ) {
        let _ = self.enter_group_stop(tg, stop_sig, false, thread);
    }

    /// A thread of `tg` takes a default stop action for `stop_sig`. The first one
    /// stops the group ([`GroupStop::Started`]); the others join it. The parent is
    /// told once every thread has stopped (Linux `do_signal_stop`). With
    /// `dequeued`, a `SIGCONT` generated since the stop signal was dequeued
    /// cancels the stop ([`GroupStop::Cancelled`]). A group that is exiting or
    /// de-threading for `execve` does not stop.
    pub fn enter_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        dequeued: bool,
        thread: &RegisteredThread,
    ) -> GroupStop {
        self.group_stop_step(tg, stop_sig, dequeued, None, thread)
    }

    /// [`Self::enter_group_stop`] by `task`, a thread of `tg`: when it starts the
    /// stop, every other thread is marked `TASK_STOP_PENDING` and gets its
    /// synthetic `SIGSTOP` under the same hold of the signal lock, so a `SIGCONT`
    /// either precedes the stop or cancels all of it.
    pub fn enter_task_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        task: Handle<Task>,
        stop_sig: i32,
        dequeued: bool,
        thread: &RegisteredThread,
    ) -> GroupStop {
        self.group_stop_step(tg, stop_sig, dequeued, Some(task), thread)
    }

    pub(super) fn record_group_stop_report_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        thread: &RegisteredThread,
    ) -> Option<(Handle<ThreadGroup>, u32, i32)> {
        let links = *self.tg_tree.read_with(pt_guard, &self.thread_groups, tg)?;
        let child_tgid = {
            let lc = self
                .tg_lifecycle
                .write_with(pt_guard, &self.thread_groups, tg)?;
            if lc.state != PROC_STATE_ALIVE {
                return None;
            }
            lc.stop_signal = stop_sig;
            lc.wait_event_flags =
                (lc.wait_event_flags & !WAIT_EVENT_CONTINUED) | WAIT_EVENT_STOPPED;
            lc.tgid
        };
        let tracer = self.ptrace_tracer(tg);
        let target = if tracer.is_valid() {
            tracer
        } else {
            links.parent
        };
        self.notify_parent_wait_queue_locked(pt_guard, target, thread)
            .then_some((target, child_tgid, stop_sig))
    }

    fn group_stop_step(
        &self,
        tg: Handle<ThreadGroup>,
        stop_sig: i32,
        dequeued: bool,
        task: Option<Handle<Task>>,
        thread: &RegisteredThread,
    ) -> GroupStop {
        let one = 1 << GROUP_STOP_COUNT_SHIFT;
        let (outcome, notify) = {
            let mut pt_guard = self.process_tree_lock.write();
            if self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .is_none()
            {
                return GroupStop::Cancelled;
            }
            let (outcome, report, reported_sig) = {
                let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                    return GroupStop::Cancelled;
                };
                let (exiting, exec_active, stopped, cur_stop_sig) = {
                    let st = tg_guard.read(&self.tg_sig_state);
                    (
                        st.exiting,
                        st.exec_task.is_valid(),
                        st.stopped,
                        st.stop_signal,
                    )
                };
                if exiting != 0 || exec_active {
                    return GroupStop::Cancelled;
                }
                if stopped & GROUP_STOPPED != 0 {
                    let counted = if let Some(t) = task {
                        if let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                            &tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            t,
                        ) {
                            if (flags & TASK_STOP_PENDING) != 0 {
                                // Clear only `TASK_STOP_PENDING`: if the sibling joined the
                                // active stop without first dequeuing its synthetic `SIGSTOP`,
                                // `TASK_STOP_SYNTH_SIGSTOP` must stay set so a later
                                // `PTRACE_CONT` / `PTRACE_DETACH` still discards it.
                                *self.task_stop_pending.write(
                                    &mut tg_guard,
                                    &self.task_tg_owner,
                                    &self.tasks,
                                    t,
                                ) = flags & !TASK_STOP_PENDING;
                            }
                            (flags & TASK_STOP_PENDING) != 0
                        } else {
                            false
                        }
                    } else {
                        true
                    };
                    let report = if counted {
                        let st = tg_guard.write(&self.tg_sig_state);
                        let left = st.stopped >> GROUP_STOP_COUNT_SHIFT;
                        if left > 0 {
                            st.stopped -= one;
                        }
                        left == 1
                    } else {
                        false
                    };
                    (GroupStop::Joined, report, cur_stop_sig)
                } else if dequeued && stopped & GROUP_STOP_DEQUEUED == 0 {
                    return GroupStop::Cancelled;
                } else {
                    let others = if let Some(t) = task {
                        self.stop_other_threads_locked(&mut tg_guard, t)
                    } else {
                        tg_guard.read(&self.tg_tasks).len().saturating_sub(1)
                    };
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.stop_task
                            .store(task.unwrap_or(Handle::INVALID), Ordering::Release);
                    }
                    let st = tg_guard.write(&self.tg_sig_state);
                    st.stopped = GROUP_STOPPED | (others << GROUP_STOP_COUNT_SHIFT);
                    st.stop_signal = stop_sig;
                    st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
                    (GroupStop::Started, others == 0, stop_sig)
                }
            };
            if !report {
                return outcome;
            }
            let notify =
                self.record_group_stop_report_locked(&mut pt_guard, tg, reported_sig, thread);
            (outcome, notify)
        };

        if let Some((parent_tg, child_tgid, reported_sig)) = notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(SIGCHLD, child_tgid, CLD_STOPPED, reported_sig);
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
        outcome
    }

    /// Record a job-control continuation on `tg` (`SIGCONT`), clearing stopped
    /// state, setting `WAIT_EVENT_CONTINUED`, waking parent's `child_wait_queue`,
    /// and queuing `SIGCHLD` to parent (unless `SA_NOCLDSTOP`).
    pub fn notify_group_continued(&self, tg: Handle<ThreadGroup>, thread: &RegisteredThread) {
        let continue_epoch =
            self.tg_signal_lock
                .write(&self.thread_groups, tg)
                .and_then(|mut tg_guard| {
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.stop_task.store(Handle::INVALID, Ordering::Release);
                    }
                    let st = tg_guard.write(&self.tg_sig_state);
                    let epoch = if st.stopped & GROUP_STOPPED != 0 {
                        st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
                        Some(st.stop_continue_epoch)
                    } else {
                        None
                    };
                    st.stopped = 0;
                    st.stop_signal = 0;
                    self.clear_group_stop_pending_locked(&mut tg_guard, false);
                    epoch
                });
        if let Some(epoch) = continue_epoch {
            self.report_group_continued(tg, epoch, thread);
        }
    }

    /// Tell the parent that `tg` continued for `expected_epoch`, unless another
    /// stop/continue transition has occurred since (stale report).
    ///
    /// Like Linux's `signal_struct->flags` (`SIGNAL_STOP_STOPPED` /
    /// `SIGNAL_STOP_CONTINUED` in `kernel/signal.c:do_notify_parent_cldstop` and
    /// `kernel/exit.c:wait_task_stopped`/`wait_task_continued`), `wait_event_flags`
    /// keeps only the latest pending stop/continue bit (overwriting the opposite bit
    /// on transition), while `SIGCHLD` is a standard coalesced signal. Checking
    /// `stop_continue_epoch == expected_epoch` under `process_tree_lock` +
    /// `tg_signal_lock` prevents a delayed continue report from an earlier running
    /// period from resurrecting `WAIT_EVENT_CONTINUED` or sending a duplicate
    /// `SIGCHLD` after a later stop/continue cycle has already been reported or
    /// consumed by the parent.
    pub(crate) fn report_group_continued(
        &self,
        tg: Handle<ThreadGroup>,
        expected_epoch: u64,
        thread: &RegisteredThread,
    ) {
        let notify = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
            else {
                return;
            };
            let stale = self
                .tg_signal_lock
                .read(&self.thread_groups, tg)
                .is_none_or(|g| {
                    let st = g.read(&self.tg_sig_state);
                    st.stopped & GROUP_STOPPED != 0 || st.stop_continue_epoch != expected_epoch
                });
            if stale {
                return;
            }
            let child_tgid = {
                let Some(lc) = self
                    .tg_lifecycle
                    .write_with(&mut pt_guard, &self.thread_groups, tg)
                else {
                    return;
                };
                if lc.state != PROC_STATE_ALIVE {
                    return;
                }
                lc.stop_signal = 0;
                lc.wait_event_flags =
                    (lc.wait_event_flags & !WAIT_EVENT_STOPPED) | WAIT_EVENT_CONTINUED;
                lc.tgid
            };
            self.notify_parent_wait_queue_locked(&pt_guard, links.parent, thread)
                .then_some((links.parent, child_tgid))
        };

        if let Some((parent_tg, child_tgid)) = notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(
                SIGCHLD,
                child_tgid,
                CLD_CONTINUED,
                rvisor_kernel_abi::signal::SIGCONT,
            );
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
    }

    /// Wake `parent`'s `child_wait_queue`; `false` when there is no parent.
    pub(super) fn notify_parent_wait_queue_locked(
        &self,
        pt_guard: &impl ReadLockToken,
        parent: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> bool {
        if !parent.is_valid() {
            return false;
        }
        if let Some(p_lc) = self
            .tg_lifecycle
            .read_with(pt_guard, &self.thread_groups, parent)
            .copied()
            && p_lc.child_wait_queue.is_valid()
        {
            let mut dummy_def = DeferredList::new();
            let _ = self
                .wait_table
                .notify(p_lc.child_wait_queue, 1, thread, &mut dummy_def);
        }
        true
    }

    pub(super) fn parent_has_nocldstop(
        &self,
        parent_tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> bool {
        self.sigaction(parent_tg, SIGCHLD, None, thread)
            .is_ok_and(|act| (act.flags & SA_NOCLDSTOP) != 0)
    }
}
