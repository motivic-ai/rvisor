use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SIG_DFL, SIG_IGN, SIGCONT, SIGKILL, SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU,
    SigInfo, SigSet,
};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{
    DraftSlot, Handle, ListLinks, PrivateOwner, RegisteredThread, RowWriteGuard,
};

use crate::signal::{
    QueuedSigInfo, SignalQueueItem, is_default_siginfo, is_disposition_ignored,
    is_job_control_signal, is_rt_signal, is_std_signal, is_uncatchable, is_valid_signal,
};

use super::{GROUP_STOPPED, TASK_STOP_PENDING, TASK_STOP_SYNTH_SIGSTOP, TaskTables};

impl TaskTables {
    // =========================================================================
    // 4b. Signal Queuing & Job-Control Preparation
    // =========================================================================

    /// Queue a task-directed signal (`tkill` / `tgkill` / synchronous fault).
    ///
    /// - Standard signals (`1..=31`) coalesce if already pending in `task`'s
    ///   private queue (returns `Ok(false)` when coalesced or ignored).
    /// - Real-time signals (`32..=64`) are appended FIFO preserving `info`,
    ///   returning `Err(Errno::EAGAIN)` if the RT queue limit is reached.
    /// - Wakes `task` from an interruptible wait; the waiter goes back to sleep if it
    ///   blocks the signal.
    pub fn queue_task_signal(
        &self,
        task: Handle<Task>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        info.signo = signo;
        self.queue_task_signal_inner(task, info, None, thread)
    }

    /// Queue a forced synchronous fault signal (e.g. `SIGSEGV`, `SIGBUS`,
    /// `SIGILL`, `SIGFPE`) on the owning task.
    ///
    /// Matches Linux `force_sig_info_to_task`: if `signo` was ignored (`SIG_IGN`)
    /// or currently masked, resets its disposition to `SIG_DFL` and unblocks it
    /// so a faulting task can never ignore or spin forever on a fatal fault.
    pub fn force_task_signal(
        &self,
        owner: &mut PrivateOwner<Task>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let was_blocked = self.blocked_mask(owner).contains(signo);
        if was_blocked && !is_uncatchable(signo) {
            let unblocked = self.blocked_mask(owner).difference(SigSet::of(signo));
            self.set_blocked_mask(owner, unblocked);
        }
        info.signo = signo;
        self.queue_task_signal_inner(owner.handle(), info, Some(was_blocked), thread)
    }

    fn queue_task_signal_inner(
        &self,
        task: Handle<Task>,
        info: SigInfo,
        force_was_blocked: Option<bool>,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(info.signo) {
            return Err(Errno::EINVAL);
        }
        let tg = self
            .task_meta(thread, task)
            .ok_or(Errno::ESRCH)?
            .thread_group;
        self.send_signal(tg, Some(task), info, force_was_blocked, thread)
    }

    /// Queue a process-directed (thread-group-wide) signal (`kill` / `SIGTERM` /
    /// `SIGKILL`).
    ///
    /// - Standard signals (`1..=31`) coalesce if already pending in `tg`'s queue.
    /// - Real-time signals (`32..=64`) are appended FIFO preserving `info`,
    ///   bounded by `max_rt_pending` (`Err(Errno::EAGAIN)` when full).
    /// - Wakes an eligible task in `tg` whose blocked mask does not block `signo`
    ///   (and wakes **all** tasks in `tg` for `SIGKILL` / `SIGSTOP`).
    pub fn queue_group_signal(
        &self,
        tg: Handle<ThreadGroup>,
        signo: i32,
        mut info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        info.signo = signo;
        self.send_signal(tg, None, info, None, thread)
    }

    fn send_signal(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
        info: SigInfo,
        force_was_blocked: Option<bool>,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        let signo = info.signo;
        let item_draft = if is_rt_signal(signo) || !is_default_siginfo(&info) {
            self.signal_items.alloc_draft(thread).map(|mut draft| {
                self.si_info.init(&mut draft, QueuedSigInfo::from_abi(info));
                self.si_links.init(&mut draft, ListLinks::unlinked());
                Some(draft)
            })
        } else {
            Ok(None)
        };

        let mut discarded = Vec::new();
        let mut tg_guard = self.signal_guard(tg, task)?;
        // Linux `prepare_signal` drops signals once `SIGNAL_GROUP_EXIT` is set,
        // before running job-control preparation (so stop signals sent to an
        // already-exiting group do not flush pending `SIGCONT` or advance
        // `stop_generation`).
        if tg_guard.read(&self.tg_sig_state).exiting != 0 && signo != SIGKILL {
            return Ok(false);
        }
        let job_control = is_job_control_signal(signo);
        let mut discarded_since = false;
        if job_control
            && let Some(continue_epoch) =
                self.prepare_job_control_signal(&mut tg_guard, signo, thread, &mut discarded)
        {
            // This sender ended a stop: the parent learns of it before a thread can take the signal.
            let stops_before = self.stop_generation(tg);
            drop(tg_guard);
            for item in discarded.drain(..) {
                let _ = self.signal_items.free(thread, item);
            }
            self.report_group_continued(tg, continue_epoch, thread);
            #[cfg(test)]
            super::run_after_continue_report_hook();
            tg_guard = self.signal_guard(tg, task)?;
            // A stop signal generated, `sigaction` ignoring `SIGCONT`, or group exit
            // since the stop ended has discarded this `SIGCONT`.
            discarded_since = tg_guard.read(&self.tg_sig_state).exiting != 0
                || self.stop_generation(tg) != stops_before;
        }
        let target_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
        let queued = if discarded_since {
            drop(tg_guard);
            Ok(false)
        } else {
            item_draft
                .map_err(|_| Errno::ENOMEM)
                .and_then(|draft| match task {
                    Some(task) => self.queue_task_signal_locked(
                        tg_guard,
                        task,
                        signo,
                        draft,
                        force_was_blocked,
                    ),
                    None => self.queue_group_signal_locked(tg_guard, signo, draft),
                })
        };
        for item in discarded {
            let _ = self.signal_items.free(thread, item);
        }
        if queued == Ok(true) {
            self.notify_signalfd_wq(target_sh, thread);
            self.notify_signalfd(tg, task, signo, thread);
        }
        queued
    }

    fn signal_guard(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
    ) -> Result<RowWriteGuard<'_, ThreadGroup>, Errno> {
        let tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        if let Some(task) = task
            && self.task_tg_owner.owner_of(&self.tasks, task) != Some(tg)
        {
            return Err(Errno::ESRCH);
        }
        Ok(tg_guard)
    }

    pub(super) fn stop_generation(&self, tg: Handle<ThreadGroup>) -> u64 {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.stop_generation.load(Ordering::Relaxed))
    }

    fn queue_task_signal_locked(
        &self,
        mut tg_guard: RowWriteGuard<'_, ThreadGroup>,
        task: Handle<Task>,
        signo: i32,
        item_draft: Option<DraftSlot<'_, SignalQueueItem>>,
        force_was_blocked: Option<bool>,
    ) -> Result<bool, Errno> {
        let held = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(SigSet::EMPTY, |a| {
                SigSet(a.held_mask.load(Ordering::Acquire))
            });

        if let Some(was_blocked) = force_was_blocked
            && !is_uncatchable(signo)
        {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            if let Some(mut sh_guard) = self.sh_lock.write(&self.signal_handlers, sh) {
                let table = sh_guard.write(&self.sh_actions);
                let act = table.get(signo);
                if act.handler == SIG_IGN || was_blocked {
                    let dfl = KernelSigAction {
                        handler: SIG_DFL,
                        flags: 0,
                        restorer: 0,
                        mask: SigSet::EMPTY,
                    };
                    table.set(signo, dfl);
                    if let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh) {
                        let bit = SigSet::of(signo).0;
                        if is_disposition_ignored(signo, dfl) {
                            ign.fetch_or(bit, Ordering::Release);
                        } else {
                            ign.fetch_and(!bit, Ordering::Release);
                        }
                    }
                }
            }
        } else if force_was_blocked.is_none() && !is_uncatchable(signo) && !held.contains(signo) {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            let bit = SigSet::of(signo).0;
            if self
                .sh_ignored
                .get_guarded(&self.signal_handlers, sh)
                .is_some_and(|ign| (ign.load(Ordering::Acquire) & bit) != 0)
            {
                return Ok(false);
            }
        }

        let mut pending = *self
            .task_pending
            .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
            .map_err(|_| Errno::ESRCH)?;

        let bit = SigSet::of(signo).0;
        if signo == SIGSTOP
            && let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                &tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                task,
            )
            && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
        {
            // A real task-directed `SIGSTOP` promotes any synthetic fan-out bit so
            // a ptrace resume will not discard it.
            *self
                .task_stop_pending
                .write(&mut tg_guard, &self.task_tg_owner, &self.tasks, task) =
                flags & !TASK_STOP_SYNTH_SIGSTOP;
        }
        if is_std_signal(signo) {
            if (pending.pending_std & bit) != 0 {
                // Coalesce duplicate standard signal; optional draft auto-aborts on drop.
                return Ok(false);
            }
            if let Some(draft) = item_draft {
                let item = draft.publish();
                pending.items.push_back_container(
                    &mut tg_guard,
                    &self.si_owner,
                    &self.signal_items,
                    &self.si_links,
                    item,
                );
                pending.std_info_mask |= bit as u32;
            }
            pending.pending_std |= bit;
        } else {
            debug_assert!(is_rt_signal(signo));
            if pending.rt_count >= self.max_rt_pending() {
                return Err(Errno::EAGAIN);
            }
            let item = item_draft
                .expect("RT signals always allocate a queue item")
                .publish();
            pending.items.push_back_container(
                &mut tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            pending.pending_rt |= bit;
            pending.rt_count += 1;
        }

        *self
            .task_pending
            .write(&mut tg_guard, &self.task_tg_owner, &self.tasks, task) = pending;

        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.pending_summary
                .store(pending.pending_mask().0, Ordering::Release);
        }

        // Not gated on the task's mask: a waiter can unblock `signo` before the store
        // above is visible to it and see nothing pending.
        let _ = self.waiters.wake_signal(task);

        Ok(true)
    }

    fn queue_group_signal_locked(
        &self,
        mut tg_guard: RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        item_draft: Option<DraftSlot<'_, SignalQueueItem>>,
    ) -> Result<bool, Errno> {
        let tg = tg_guard.handle();
        let tasks_head = tg_guard.read(&self.tg_tasks).head;

        // Check ignore disposition: on Linux, if handler is SIG_IGN (or default
        // ignore) and no task in the group masks the signal (e.g. for sigwait),
        // drop immediately without queuing or waking sleepers.
        if !is_uncatchable(signo) {
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            let bit = SigSet::of(signo).0;
            let ignored = self
                .sh_ignored
                .get_guarded(&self.signal_handlers, sh)
                .is_some_and(|ign| (ign.load(Ordering::Acquire) & bit) != 0);
            if ignored {
                let mut any_blocks = false;
                let mut cur = tasks_head;
                while cur.is_valid() {
                    let next = self
                        .task_tg_links
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_or(Handle::INVALID, |l| l.next);
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur)
                        && SigSet(a.held_mask.load(Ordering::Acquire)).contains(signo)
                    {
                        any_blocks = true;
                        break;
                    }
                    cur = next;
                }
                if !any_blocks {
                    return Ok(false);
                }
            }
        }

        let mut pending = tg_guard.read(&self.tg_sig_state).pending;
        let bit = SigSet::of(signo).0;
        if is_std_signal(signo) {
            if (pending.pending_std & bit) != 0 {
                return Ok(false);
            }
            if let Some(draft) = item_draft {
                let item = draft.publish();
                pending.items.push_back_container(
                    &mut tg_guard,
                    &self.si_owner,
                    &self.signal_items,
                    &self.si_links,
                    item,
                );
                pending.std_info_mask |= bit as u32;
            }
            pending.pending_std |= bit;
        } else {
            debug_assert!(is_rt_signal(signo));
            if pending.rt_count >= self.max_rt_pending() {
                return Err(Errno::EAGAIN);
            }
            let item = item_draft
                .expect("RT signals always allocate a queue item")
                .publish();
            pending.items.push_back_container(
                &mut tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            pending.pending_rt |= bit;
            pending.rt_count += 1;
        }

        tg_guard.write(&self.tg_sig_state).pending = pending;
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.pending_summary
                .store(pending.pending_mask().0, Ordering::Release);
        }

        // Dekker fence pairing with `TaskWaiter::block_on_waiter`'s
        // `in_interruptible_wait.store(true, Release); fence(SeqCst); load(pending_summary)`:
        // ensures our scan of `is_in_interruptible_wait(cur)` below cannot miss a
        // task entering an interruptible wait concurrently with `pending_summary.store`.
        core::sync::atomic::fence(Ordering::SeqCst);

        // Wake eligible task(s) in the thread group.
        let wake_all = is_uncatchable(signo);
        let mut fallback_target = Handle::INVALID;
        let mut woke_sleeping = false;
        let mut cur = tasks_head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            let eligible = wake_all
                || self
                    .task_atomics
                    .get_guarded(&self.tasks, cur)
                    .is_some_and(|a| {
                        !SigSet(a.blocked_mask.load(Ordering::Acquire))
                            .without_uncatchable()
                            .contains(signo)
                    });
            if eligible {
                if wake_all {
                    let _ = self.waiters.wake_signal(cur);
                } else if self.waiters.is_in_interruptible_wait(cur) {
                    let _ = self.waiters.wake_signal(cur);
                    woke_sleeping = true;
                    break;
                } else if !fallback_target.is_valid() {
                    fallback_target = cur;
                }
            }
            cur = next;
        }
        if !wake_all && !woke_sleeping && fallback_target.is_valid() {
            let _ = self.waiters.wake_signal(fallback_target);
        }

        Ok(true)
    }

    /// Linux `prepare_signal` for a job-control signal, on the guard that then queues it:
    /// discards the opposite pending signals of the group and of every thread. `SIGCONT`
    /// also ends a group stop and wakes every thread, returning `Some(continue_epoch)`
    /// so the caller reports the continue before queueing the signal (unless a stop
    /// signal, `sigaction` ignore of `SIGCONT`, or group exit intervened meanwhile).
    fn prepare_job_control_signal(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        thread: &RegisteredThread,
        discarded: &mut Vec<Handle<SignalQueueItem>>,
    ) -> Option<u64> {
        let tg = tg_guard.handle();
        if signo != SIGCONT {
            self.discard_signal_in_group_locked(tg_guard, tg, SIGCONT, thread, discarded);
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.stop_generation.fetch_add(1, Ordering::Relaxed);
            }
            return None;
        }
        for stop in [SIGSTOP, SIGTSTP, SIGTTIN, SIGTTOU] {
            self.discard_signal_in_group_locked(tg_guard, tg, stop, thread, discarded);
        }
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.stop_task.store(Handle::INVALID, Ordering::Release);
        }
        let st = tg_guard.write(&self.tg_sig_state);
        let continue_epoch = if st.stopped & GROUP_STOPPED != 0 {
            st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
            Some(st.stop_continue_epoch)
        } else {
            None
        };
        st.stopped = 0;
        st.stop_signal = 0;
        self.clear_group_stop_pending_locked(tg_guard, false);
        if continue_epoch.is_some() {
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                let _ = self.waiters.wake_event(cur);
                cur = self
                    .task_tg_links
                    .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
        }
        continue_epoch
    }

    /// Clear `task_stop_pending` on every thread in `tg_tasks` under `tg_signal_lock`.
    /// When `discard_synth_sigstop` is true, also remove any synthetic bare `SIGSTOP`
    /// queued by [`Self::stop_other_threads_locked`] while preserving real signals.
    pub(crate) fn clear_group_stop_pending_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        discard_synth_sigstop: bool,
    ) {
        let stop_bit = SigSet::of(SIGSTOP).0;
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                cur,
            ) && flags != 0
            {
                if discard_synth_sigstop
                    && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
                    && let Ok(&before) = self.task_pending.try_read_from_write(
                        tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        cur,
                    )
                    && (before.pending_std & stop_bit) != 0
                    && (before.std_info_mask & (stop_bit as u32)) == 0
                {
                    let mut queue = before;
                    queue.pending_std &= !stop_bit;
                    *self
                        .task_pending
                        .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = queue;
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                        a.pending_summary
                            .store(queue.pending_mask().0, Ordering::Release);
                    }
                }
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = 0;
            }
            cur = next;
        }
    }

    /// `true` while `tg` is in a job-control stop.
    pub fn is_group_stopped(&self, tg: Handle<ThreadGroup>) -> bool {
        self.tg_signal_lock
            .read(&self.thread_groups, tg)
            .is_some_and(|g| (g.read(&self.tg_sig_state).stopped & GROUP_STOPPED) != 0)
    }

    /// The group stop has begun: mark every thread but `except` with
    /// `TASK_STOP_PENDING` (and `except` with `0`), queue a synthetic task-directed
    /// `SIGSTOP` on each sibling that does not already have one pending, and return
    /// the exact number of siblings marked (Linux `do_signal_stop`).
    pub(crate) fn stop_other_threads_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        except: Handle<Task>,
    ) -> u32 {
        let bit = SigSet::of(SIGSTOP).0;
        let mut marked = 0u32;
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if cur == except {
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = 0;
            } else {
                marked += 1;
                let mut flags = TASK_STOP_PENDING;
                if let Ok(&before) = self.task_pending.try_read_from_write(
                    tg_guard,
                    &self.task_tg_owner,
                    &self.tasks,
                    cur,
                ) && before.pending_std & bit == 0
                {
                    let mut queue = before;
                    queue.pending_std |= bit;
                    *self
                        .task_pending
                        .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = queue;
                    if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                        a.pending_summary
                            .store(queue.pending_mask().0, Ordering::Release);
                    }
                    flags |= TASK_STOP_SYNTH_SIGSTOP;
                    let _ = self.waiters.wake_signal(cur);
                }
                *self
                    .task_stop_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = flags;
            }
            cur = next;
        }
        marked
    }

    /// Lock-free fast check: returns `true` if `task` currently has any
    /// unblocked pending signal (either task-directed or group-directed).
    #[inline]
    pub fn has_deliverable_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> bool {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return false;
        };
        let blocked = self.task_private.get(owner).blocked_sigset();
        self.has_deliverable_signal_fast(task, meta.thread_group, blocked)
    }

    #[inline]
    pub(super) fn has_deliverable_signal_fast(
        &self,
        task: Handle<Task>,
        tg: Handle<ThreadGroup>,
        blocked: SigSet,
    ) -> bool {
        let eff_blocked = blocked.without_uncatchable().0;
        let task_pend = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let tg_pend = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        ((task_pend | tg_pend) & !eff_blocked) != 0
    }
}
