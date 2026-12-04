use core::sync::atomic::Ordering;
use std::sync::Weak;

use rvisor_kernel_abi::epoll::{EPOLLIN, EPOLLRDNORM};
use rvisor_kernel_abi::signal::{
    KernelSigAction, SA_RESETHAND, SIG_DFL, SIG_IGN, SIGKILL, SIGSTOP, SigInfo, SigSet,
};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{SignalHandlers, Task, ThreadGroup, WaitQueue};
use rvisor_kernel_table::{
    DeferredList, Handle, PrivateOwner, RegisteredThread, RowWriteGuard, held_lock_count,
};

use crate::signal::{
    DefaultSignalAction, DeliveredSignal, PendingSignalQueue, SignalDisposition, SignalQueueItem,
    default_signal_action, is_disposition_ignored, is_rt_signal, is_std_signal, is_uncatchable,
    is_valid_signal,
};

use super::{
    EpollWakeDrainer, GROUP_STOP_DEQUEUED, SignalFdNotifier, TASK_STOP_SYNTH_SIGSTOP, TaskTables,
};

impl TaskTables {
    // =========================================================================
    // 4c. Signalfd Notification, Signal Dequeue/Delivery, and Group Queries
    // =========================================================================

    /// Install an optional signal-queued observation hook.
    pub fn set_signalfd_notifier(&self, notifier: Weak<dyn SignalFdNotifier>) {
        *self.signalfd_notifier.write().unwrap() = Some(notifier);
        self.has_signalfd_notifier.store(true, Ordering::Release);
    }

    /// Install the epoll deferred-wake drainer (wired once by `rvisor-kernel-fs::Vfs`).
    pub fn set_epoll_wake_drainer(&self, drainer: Weak<dyn EpollWakeDrainer>) {
        *self.epoll_drainer.write().unwrap() = Some(drainer);
    }

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`] if one has been lazily allocated.
    #[inline]
    pub fn signalfd_wait_queue_if_present(
        &self,
        sh: Handle<SignalHandlers>,
    ) -> Option<Handle<WaitQueue>> {
        let wq = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)?
            .load(Ordering::Acquire);
        wq.is_valid().then_some(wq)
    }

    /// Sentinel stored in `sh_signalfd_wq` during [`Self::teardown_signal_handlers`].
    ///
    /// Live `WaitQueue` handles carry odd generations and unallocated cells hold
    /// [`Handle::INVALID`] (`generation == 0`), so an even non-zero generation
    /// (`!is_valid() && != Handle::INVALID`) permanently blocks a racing
    /// [`Self::ensure_signalfd_wait_queue`] from publishing a newly allocated queue
    /// onto a torn-down `SignalHandlers` row.
    pub(super) const SIGNALFD_WQ_CLOSED: Handle<WaitQueue> = Handle::from_raw_parts(0, 2);

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`], lazily allocating it on first use.
    pub fn ensure_signalfd_wait_queue(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        let cell = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)
            .ok_or(HostError::NotFound)?;
        let existing = cell.load(Ordering::Acquire);
        if existing.is_valid() {
            return Ok(existing);
        }
        if existing == Self::SIGNALFD_WQ_CLOSED {
            return Err(HostError::NotFound);
        }
        let new_wq = self.wait_table.create_queue(thread)?;
        match cell.compare_exchange(Handle::INVALID, new_wq, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Ok(new_wq),
            Err(winner) => {
                let _ = self.wait_table.destroy_queue(new_wq, thread);
                if winner.is_valid() {
                    Ok(winner)
                } else {
                    Err(HostError::NotFound)
                }
            }
        }
    }

    /// Return the per-[`SignalHandlers`] signalfd [`WaitQueue`] for `task`'s current
    /// signal-handler table, lazily allocating it on first use.
    pub fn ensure_task_signalfd_wait_queue(
        &self,
        task: Handle<Task>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        let sh = self
            .task_signal_handlers(thread, task)
            .ok_or(HostError::NotFound)?;
        self.ensure_signalfd_wait_queue(sh, thread)
    }

    #[inline]
    pub(super) fn notify_signalfd_wq(&self, sh: Handle<SignalHandlers>, thread: &RegisteredThread) {
        let Some(wq) = self.signalfd_wait_queue_if_present(sh) else {
            return;
        };
        let mut deferred = DeferredList::new();
        let _ = self
            .wait_table
            .notify(wq, EPOLLIN | EPOLLRDNORM, thread, &mut deferred);
        if !deferred.is_empty() {
            self.drain_epoll_deferred(thread, &mut deferred);
        }
    }

    fn drain_epoll_deferred(&self, thread: &RegisteredThread, deferred: &mut DeferredList) {
        if deferred.is_empty() {
            return;
        }
        debug_assert_eq!(
            held_lock_count(),
            0,
            "epoll deferred wakes must be drained with zero kernel locks held"
        );
        let drainer = self
            .epoll_drainer
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(d) = drainer {
            d.drain_deferred(thread, deferred);
        } else {
            let _ = self.wait_table.drain_deferred(deferred, thread, |_| {});
        }
    }

    #[inline]
    pub(super) fn notify_signalfd(
        &self,
        tg: Handle<ThreadGroup>,
        task: Option<Handle<Task>>,
        signo: i32,
        thread: &RegisteredThread,
    ) {
        if !self.has_signalfd_notifier.load(Ordering::Acquire) {
            return;
        }
        let notifier = self
            .signalfd_notifier
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade);
        if let Some(n) = notifier {
            n.on_signal_queued(tg, task, signo, thread);
        }
    }

    /// Lock-free union of all pending signals for `(task, tg)` (used by `signalfd` `poll_readiness`).
    #[inline]
    pub fn pending_signals_for_handles(
        &self,
        task: Handle<Task>,
        tg: Handle<ThreadGroup>,
    ) -> SigSet {
        let task_pend = self
            .task_atomics
            .get_guarded(&self.tasks, task)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let tg_pend = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        SigSet(task_pend | tg_pend)
    }

    /// Read the union of all pending (including currently blocked) signals for
    /// `task` (`rt_sigpending(2)`).
    pub fn pending_signals(&self, owner: &PrivateOwner<Task>, thread: &RegisteredThread) -> SigSet {
        let task = owner.handle();
        let Some(meta) = self.task_meta(thread, task) else {
            return SigSet::EMPTY;
        };
        self.pending_signals_for_handles(task, meta.thread_group)
    }

    /// Dequeue the next unblocked deliverable signal for `owner`, resolving its
    /// [`KernelSigAction`] and [`SignalDisposition`] without race or deadlock
    /// across shared `CLONE_SIGHAND` handler sets.
    ///
    /// Strictly follows `LockLevel::ThreadGroupSignal` -> `LockLevel::SignalHandlers`:
    /// - Fast lock-free exit (`None`) when no unblocked signal is pending.
    /// - Prioritizes `SIGKILL`, then task-directed pending signals, then
    ///   group-directed pending signals (lowest signal number first; FIFO
    ///   within each RT signal number).
    /// - Discards signals whose current disposition is `SIG_IGN` (or default
    ///   `Ignore`) and loops to find the next deliverable signal.
    /// - Honors `SA_RESETHAND` atomically under `SignalHandlers` write lock.
    pub fn dequeue_deliverable_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Option<DeliveredSignal> {
        let task = owner.handle();
        let meta = self.task_meta(thread, task)?;
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();

        // Fast lock-free path when nothing deliverable is pending.
        if !self.has_deliverable_signal_fast(task, tg, blocked) {
            return None;
        }

        // Stack-backed fast path for freeing at most 1 item with zero heap allocation.
        let mut first_freed: Option<Handle<SignalQueueItem>> = None;
        let mut extra_freed: Vec<Handle<SignalQueueItem>> = Vec::new();
        let delivered = {
            let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;

            loop {
                let (signo, info, from_group_queue, popped_item) =
                    match self.pop_next_signal_locked(&mut tg_guard, tg, task, blocked, thread) {
                        Some(found) => found,
                        None => break None,
                    };
                if let Some(item) = popped_item {
                    if first_freed.is_none() {
                        first_freed = Some(item);
                    } else {
                        extra_freed.push(item);
                    }
                }
                if signo == SIGSTOP
                    && !from_group_queue
                    && let Ok(&flags) = self.task_stop_pending.try_read_from_write(
                        &tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        task,
                    )
                    && (flags & TASK_STOP_SYNTH_SIGSTOP) != 0
                {
                    *self.task_stop_pending.write(
                        &mut tg_guard,
                        &self.task_tg_owner,
                        &self.tasks,
                        task,
                    ) = flags & !TASK_STOP_SYNTH_SIGSTOP;
                }

                if let Some(resolved) = self.resolve_signal_disposition_locked(
                    &mut tg_guard,
                    signo,
                    info,
                    from_group_queue,
                ) {
                    break Some(resolved);
                }
            }
        };

        if let Some(item) = first_freed {
            let _ = self.signal_items.free(thread, item);
        }
        for item in extra_freed {
            let _ = self.signal_items.free(thread, item);
        }

        delivered
    }

    /// Resolve `signo`'s current disposition under `tg_signal_lock` (honoring
    /// `SA_RESETHAND` and setting `GROUP_STOP_DEQUEUED` for default stop signals).
    /// Returns `None` if `signo` is currently ignored (or default-ignored/continue).
    fn resolve_signal_disposition_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        signo: i32,
        info: SigInfo,
        from_group_queue: bool,
    ) -> Option<DeliveredSignal> {
        let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
        let mut action = if is_uncatchable(signo) {
            KernelSigAction {
                handler: SIG_DFL,
                flags: 0,
                restorer: 0,
                mask: SigSet::EMPTY,
            }
        } else {
            let sh_guard = self.sh_lock.read(&self.signal_handlers, sh)?;
            sh_guard.read(&self.sh_actions).get(signo)
        };

        if !is_uncatchable(signo)
            && action.handler != SIG_DFL
            && action.handler != SIG_IGN
            && (action.flags & SA_RESETHAND) != 0
        {
            let mut sh_wguard = self.sh_lock.write(&self.signal_handlers, sh)?;
            let table = sh_wguard.write(&self.sh_actions);
            action = table.get(signo);
            if action.handler != SIG_DFL
                && action.handler != SIG_IGN
                && (action.flags & SA_RESETHAND) != 0
            {
                let dfl = KernelSigAction {
                    handler: SIG_DFL,
                    flags: 0,
                    restorer: 0,
                    mask: SigSet::EMPTY,
                };
                table.set(signo, dfl);
                if is_disposition_ignored(signo, dfl)
                    && let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh)
                {
                    ign.fetch_or(SigSet::of(signo).0, Ordering::Release);
                }
            }
        }

        if is_disposition_ignored(signo, action) {
            return None;
        }

        let disposition = if action.handler == SIG_DFL || is_uncatchable(signo) {
            SignalDisposition::Default(default_signal_action(signo))
        } else {
            SignalDisposition::Caught
        };
        if disposition == SignalDisposition::Default(DefaultSignalAction::Stop) {
            tg_guard.write(&self.tg_sig_state).stopped |= GROUP_STOP_DEQUEUED;
        }

        Some(DeliveredSignal {
            signo,
            info,
            action,
            disposition,
            from_group_queue,
        })
    }

    /// Lock-free read of any pending ptrace substitute signal recorded for `owner`
    /// by a tracer's `PTRACE_CONT` / `PTRACE_DETACH` (`0` when none).
    #[inline]
    pub fn ptrace_resume_sig(&self, owner: &PrivateOwner<Task>) -> i32 {
        self.task_atomics
            .get_guarded(&self.tasks, owner.handle())
            .map_or(0, |a| a.ptrace_resume_sig.load(Ordering::Acquire))
    }

    /// Clear any pending ptrace substitute signal recorded for `owner`.
    #[inline]
    pub fn clear_ptrace_resume_sig(&self, owner: &PrivateOwner<Task>) {
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, owner.handle()) {
            a.ptrace_resume_sig.store(0, Ordering::Release);
        }
    }

    /// Consume and resolve any pending ptrace substitute signal recorded for `owner`
    /// (Linux `ptrace_signal()` in `kernel/signal.c`):
    ///
    /// - If the substitute signal is blocked by `owner`'s `blocked_mask` (note
    ///   `SIGKILL` and `SIGSTOP` can never be blocked), requeue it onto `owner`'s
    ///   own thread-directed queue (`PIDTYPE_PID`) with all job-control generation
    ///   side effects (discarding opposite job-control signals and bumping
    ///   `stop_generation` for stop signals), and return `None`.
    /// - If unblocked, resolve its disposition directly without touching any
    ///   pending queue or job-control generation state, returning `Some(DeliveredSignal)`
    ///   for direct delivery (or `None` if ignored / default-continue).
    pub fn resolve_ptrace_substitute_signal(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
    ) -> Option<DeliveredSignal> {
        let task = owner.handle();
        let sig = self
            .task_atomics
            .get_guarded(&self.tasks, task)?
            .ptrace_resume_sig
            .swap(0, Ordering::AcqRel);
        if sig == 0 || !is_valid_signal(sig) {
            return None;
        }
        let meta = self.task_meta(thread, task)?;
        let tg = meta.thread_group;
        let blocked = self.task_private.get(owner).blocked_sigset();
        let info = SigInfo {
            signo: sig,
            ..SigInfo::default()
        };
        if !is_uncatchable(sig) && blocked.contains(sig) {
            let _ = self.queue_task_signal(task, sig, info, thread);
            return None;
        }
        let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;
        self.resolve_signal_disposition_locked(&mut tg_guard, sig, info, false)
    }

    /// Dequeue the lowest pending signal in `set` (task queue first, then the
    /// group queue) regardless of the blocked mask and disposition, for
    /// `rt_sigtimedwait(2)`. `SIGKILL`/`SIGSTOP` are never taken: a pending
    /// `SIGKILL` makes this return `None` so normal delivery terminates the group.
    pub fn dequeue_signal_in_set(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
        set: SigSet,
    ) -> Option<SigInfo> {
        let set = set.without_uncatchable();
        let pending = self.pending_signals(owner, thread);
        if pending.contains(SIGKILL) || (pending.0 & set.0) == 0 {
            return None;
        }
        let task = owner.handle();
        let tg = self.task_meta(thread, task)?.thread_group;
        let popped = {
            let mut tg_guard = self.tg_signal_lock.write(&self.thread_groups, tg)?;
            self.pop_next_signal_locked(&mut tg_guard, tg, task, SigSet(!set.0), thread)
        };
        let (signo, info, _, item) = popped?;
        if let Some(item) = item {
            let _ = self.signal_items.free(thread, item);
        }
        debug_assert!(set.contains(signo));
        Some(info)
    }

    /// Pop the highest-priority unblocked signal from either the task queue or
    /// the thread-group queue while holding `tg_signal_lock`.
    fn pop_next_signal_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        tg: Handle<ThreadGroup>,
        task: Handle<Task>,
        blocked: SigSet,
        thread: &RegisteredThread,
    ) -> Option<(i32, SigInfo, bool, Option<Handle<SignalQueueItem>>)> {
        let mut task_q = *self
            .task_pending
            .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, task)
            .ok()?;
        let mut group_q = tg_guard.read(&self.tg_sig_state).pending;

        let task_sig = task_q.next_deliverable_signo(blocked);
        let group_sig = group_q.next_deliverable_signo(blocked);

        // Prioritize SIGKILL from either queue, else task-directed queue before group queue.
        let (use_group, signo) = match (task_sig, group_sig) {
            (Some(SIGKILL), _) => (false, SIGKILL),
            (_, Some(SIGKILL)) => (true, SIGKILL),
            (Some(s), _) => (false, s),
            (None, Some(s)) => (true, s),
            (None, None) => return None,
        };

        if use_group {
            let (info, popped) =
                self.dequeue_signo_from_queue_locked(tg_guard, &mut group_q, signo, thread);
            tg_guard.write(&self.tg_sig_state).pending = group_q;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.pending_summary
                    .store(group_q.pending_mask().0, Ordering::Release);
            }
            Some((signo, info, true, popped))
        } else {
            let (info, popped) =
                self.dequeue_signo_from_queue_locked(tg_guard, &mut task_q, signo, thread);
            *self
                .task_pending
                .write(tg_guard, &self.task_tg_owner, &self.tasks, task) = task_q;
            if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
                a.pending_summary
                    .store(task_q.pending_mask().0, Ordering::Release);
            }
            Some((signo, info, false, popped))
        }
    }

    fn dequeue_signo_from_queue_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        queue: &mut PendingSignalQueue,
        signo: i32,
        thread: &RegisteredThread,
    ) -> (SigInfo, Option<Handle<SignalQueueItem>>) {
        let bit = SigSet::of(signo).0;
        let mut found_info = SigInfo {
            signo,
            ..SigInfo::default()
        };

        // Fast path: standard signal with default SigInfo (no SignalQueueItem allocated).
        if is_std_signal(signo) && (queue.std_info_mask & (bit as u32)) == 0 {
            queue.pending_std &= !bit;
            return (found_info, None);
        }

        let mut target_item = Handle::INVALID;
        let mut another_same_rt = false;
        {
            let pin = thread.pin();
            let mut cur = queue.items.head;
            while cur.is_valid() {
                let next = self
                    .si_links
                    .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Some(qinfo) = self.si_info.get(&pin, &self.signal_items, cur)
                    && qinfo.signo == signo
                {
                    if !target_item.is_valid() {
                        target_item = cur;
                        found_info = qinfo.to_abi();
                        if is_std_signal(signo) {
                            break;
                        }
                    } else {
                        another_same_rt = true;
                        break;
                    }
                }
                cur = next;
            }
        }

        let popped = if target_item.is_valid() {
            queue.items.remove_container(
                tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                target_item,
            );
            Some(target_item)
        } else {
            None
        };

        if is_std_signal(signo) {
            queue.pending_std &= !bit;
            queue.std_info_mask &= !(bit as u32);
        } else {
            queue.rt_count = queue.rt_count.saturating_sub(1);
            if !another_same_rt {
                queue.pending_rt &= !bit;
            }
        }

        (found_info, popped)
    }

    pub(super) fn discard_signal_in_group_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        tg: Handle<ThreadGroup>,
        signo: i32,
        thread: &RegisteredThread,
        discarded_items: &mut Vec<Handle<SignalQueueItem>>,
    ) {
        let bit = SigSet::of(signo).0;
        // 1. Group queue.
        let mut group_q = tg_guard.read(&self.tg_sig_state).pending;
        if (group_q.pending_mask().0 & bit) != 0 {
            self.remove_all_signo_locked(tg_guard, &mut group_q, signo, thread, discarded_items);
            tg_guard.write(&self.tg_sig_state).pending = group_q;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.pending_summary
                    .store(group_q.pending_mask().0, Ordering::Release);
            }
        }

        // 2. Every task's private queue in this thread group.
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if let Ok(mut task_q) = self
                .task_pending
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .copied()
                && (task_q.pending_mask().0 & bit) != 0
            {
                self.remove_all_signo_locked(tg_guard, &mut task_q, signo, thread, discarded_items);
                *self
                    .task_pending
                    .write(tg_guard, &self.task_tg_owner, &self.tasks, cur) = task_q;
                if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                    a.pending_summary
                        .store(task_q.pending_mask().0, Ordering::Release);
                }
            }
            cur = next;
        }
    }

    fn remove_all_signo_locked(
        &self,
        tg_guard: &mut RowWriteGuard<'_, ThreadGroup>,
        queue: &mut PendingSignalQueue,
        signo: i32,
        thread: &RegisteredThread,
        discarded_items: &mut Vec<Handle<SignalQueueItem>>,
    ) {
        let bit = SigSet::of(signo).0;
        if is_std_signal(signo) && (queue.std_info_mask & (bit as u32)) == 0 {
            queue.pending_std &= !bit;
            return;
        }

        let mut to_remove = Vec::new();
        {
            let pin = thread.pin();
            let mut cur = queue.items.head;
            while cur.is_valid() {
                let next = self
                    .si_links
                    .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                    .map_or(Handle::INVALID, |l| l.next);
                if let Some(qinfo) = self.si_info.get(&pin, &self.signal_items, cur)
                    && qinfo.signo == signo
                {
                    to_remove.push(cur);
                }
                cur = next;
            }
        }

        let is_rt = is_rt_signal(signo);
        for item in to_remove {
            queue.items.remove_container(
                tg_guard,
                &self.si_owner,
                &self.signal_items,
                &self.si_links,
                item,
            );
            if is_rt {
                queue.rt_count = queue.rt_count.saturating_sub(1);
            }
            discarded_items.push(item);
        }

        if is_std_signal(signo) {
            queue.pending_std &= !bit;
            queue.std_info_mask &= !(bit as u32);
        } else {
            queue.pending_rt &= !bit;
        }
    }

    /// Return whether group exit has been initiated on `tg` and its exit status.
    pub fn thread_group_exit_status(&self, tg: Handle<ThreadGroup>) -> Option<(bool, i32)> {
        let guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let st = guard.read(&self.tg_sig_state);
        Some((st.exiting != 0, st.exit_status))
    }

    /// Lock-free check whether `tg` has initiated group exit.
    #[inline]
    pub fn is_group_exiting(&self, tg: Handle<ThreadGroup>) -> bool {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .is_some_and(|a| a.group_exiting.load(Ordering::Acquire) != 0)
    }

    /// Lock-free count of currently live tasks in `tg`.
    #[inline]
    pub fn thread_group_live_tasks(&self, tg: Handle<ThreadGroup>) -> Option<u32> {
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map(|a| a.live_tasks.load(Ordering::Acquire))
    }

    /// Read the parent `ThreadGroup` and child count under `LockLevel::ProcessTree`.
    pub fn thread_group_tree_info(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<(Handle<ThreadGroup>, u32)> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        Some((links.parent, links.children.len()))
    }
}
