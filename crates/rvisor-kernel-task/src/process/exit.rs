use core::sync::atomic::Ordering;

use rvisor_kernel_abi::signal::{SA_NOCLDWAIT, SI_KERNEL, SIG_IGN, SIGCHLD, SIGKILL, SigInfo};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{
    DeferredList, GlobalWriteGuard, Handle, ListHead, ListLinks, Plain, PrivateOwner,
    RegisteredThread,
};

use crate::signal::PendingSignalQueue;
use crate::tables::{
    GROUP_STOP_COUNT_SHIFT, GROUP_STOPPED, TASK_FLAG_EXITING, TASK_STOP_PENDING, TaskTables,
};

use super::{
    CLD_STOPPED, ExitStatus, ExitTaskResult, PROC_STATE_ALIVE, PROC_STATE_REAPED,
    PROC_STATE_ZOMBIE, PTRACE_O_EXITKILL, group_exit_wstatus, make_sigchld_info,
};

impl TaskTables {
    /// Initiate group exit (`exit_group` or fatal signal) with an explicit
    /// Linux [`ExitStatus`] (`Normal(code)` or `Signaled { signo, core_dumped }`),
    /// recording the encoded `wstatus` and waking all sibling tasks in `tg`
    /// blocked in interruptible waits.
    pub fn initiate_group_exit_status(&self, tg: Handle<ThreadGroup>, status: ExitStatus) {
        let wstatus = status.to_wstatus();
        let raw_exit_code = match status {
            ExitStatus::Normal(c) => c,
            ExitStatus::Signaled { signo, .. } => signo,
            ExitStatus::RawWstatus(raw) => raw,
        };
        {
            let mut pt_guard = self.process_tree_lock.write();
            if let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
                && lc.wait_status_explicit == 0
            {
                lc.wait_status = wstatus;
                lc.wait_status_explicit = 1;
            }
        }
        self.initiate_group_exit(tg, raw_exit_code);
    }

    /// Exit a task cleanly with an explicit Linux [`ExitStatus`].
    ///
    /// - **Non-last thread in `ThreadGroup`:** clears `clear_child_tid` (returned
    ///   in [`ExitTaskResult`] so the caller writes `0` + wakes 1 futex waiter),
    ///   drains task-directed signals, detaches from `ThreadGroup`, and wakes any
    ///   group-exit waiter if `exit_group` is in progress.
    /// - **Last thread in `ThreadGroup`:** transitions `ThreadGroup` to
    ///   `PROC_STATE_ZOMBIE` with encoded Linux `wstatus`, reparents any
    ///   surviving children to the nearest alive child subreaper ancestor or
    ///   `init` (`pid 1`) under `LockLevel::ProcessTree`, wakes the parent's
    ///   (and any reparent-target's) `child_wait_queue`, and queues `exit_signal`
    ///   (`SIGCHLD`) to the parent!
    pub fn exit_task_with_status(
        &self,
        mut owner: PrivateOwner<Task>,
        status: ExitStatus,
        thread: &RegisteredThread,
    ) -> ExitTaskResult {
        // RAII guard ensures STW cannot return `WorldStoppedGuard` while this
        // exiting task is still mutating `ProcessTree`, `ThreadGroupSignal`,
        // `WaitQueue`, table frees, or `SIGCHLD` delivery. Incremented with
        // `SeqCst` BEFORE `TASK_FLAG_EXITING` is published so STW's scan of
        // `alive_tasks()` -> `exiting_in_flight()` can never miss an in-flight exit.
        struct ExitingInFlightGuard<'a>(&'a TaskTables);
        impl Drop for ExitingInFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.exiting_in_flight.fetch_sub(1, Ordering::SeqCst);
                self.0.notify_stw_progress();
            }
        }
        self.exiting_in_flight.fetch_add(1, Ordering::SeqCst);
        let _exit_guard = ExitingInFlightGuard(self);

        let task = owner.handle();
        let (clear_child_tid, robust_list_head, robust_list_len) = {
            let st = self.private_state_mut(&mut owner);
            let cct = st.clear_child_tid;
            st.clear_child_tid = 0;
            (cct, st.robust_list_head, st.robust_list_len)
        };

        let Some(meta) = self.task_meta(thread, task) else {
            owner.unbind(&self.task_ownership, &self.tasks);
            self.waiters.unbind_task(task);
            self.clear_task_groups(task);
            return ExitTaskResult {
                task,
                thread_group: Handle::INVALID,
                tid: 0,
                tgid: 0,
                clear_child_tid,
                robust_list_head,
                robust_list_len,
                was_last_in_group: false,
                wait_status: status.to_wstatus(),
                group_exited: false,
                orphaned_pgrp_signaled: false,
                exitkill_signaled: Vec::new(),
                pdeathsig_signaled: Vec::new(),
            };
        };
        let tg = meta.thread_group;
        let tid = meta.tid;
        let tgid = meta.tgid;

        let unblocked = !self.blocked_mask(&owner).0;

        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            let code_val = match status {
                ExitStatus::Normal(c) => c,
                ExitStatus::Signaled { signo, .. } => signo,
                ExitStatus::RawWstatus(raw) => raw,
            };
            a.exit_code.store(code_val, Ordering::Release);
            a.ptrace_resume_sig.store(0, Ordering::Release);
            a.state_flags.store(TASK_FLAG_EXITING, Ordering::SeqCst);
        }

        owner.unbind(&self.task_ownership, &self.tasks);
        self.waiters.unbind_task(task);
        self.remove_tid_index(tid);
        self.clear_task_groups(task);

        let mut items_to_free = Vec::new();
        let mut parent_sig_notify: Option<(Handle<ThreadGroup>, i32, SigInfo)> = None;
        let mut parent_stop_notify: Option<(Handle<ThreadGroup>, u32, i32)> = None;
        let mut reparent_sig_notify: Option<(Handle<ThreadGroup>, i32, SigInfo)> = None;
        let mut orphaned_pgrps_to_kill: Vec<u32> = Vec::new();
        let mut final_wstatus = status.to_wstatus();
        let mut group_exited = false;
        let mut auto_reap_wqs = (Handle::INVALID, Handle::INVALID);
        let mut auto_reap_sh = Handle::INVALID;
        let mut auto_reaped = false;
        let mut ptrace_exit_tracees: Vec<(Handle<ThreadGroup>, bool)> = Vec::new();
        let mut pdeathsig_children: Vec<Handle<ThreadGroup>> = Vec::new();

        let last_in_group = {
            let mut pt_guard = self.process_tree_lock.write();

            // Step 1: Drain task-directed signals, decide group-stop participation, and
            // unlink task from ThreadGroup under ProcessTree (70) -> ThreadGroupSignal (80),
            // then drop ThreadGroupSignal!
            let (remaining, group_exiting_status, stop_completed_sig) =
                if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
                    if let Ok(mut pending) = self
                        .task_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
                        .copied()
                    {
                        while let Some(item) = pending.items.pop_front_container(
                            &mut tg_guard,
                            &self.si_owner,
                            &self.signal_items,
                            &self.si_links,
                        ) {
                            items_to_free.push(item);
                        }
                        pending.pending_std = 0;
                        pending.pending_rt = 0;
                        pending.rt_count = 0;
                        pending.std_info_mask = 0;
                        *self.task_pending.write(
                            &mut tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            task,
                        ) = pending;
                    }

                    let was_stop_pending = if let Ok(&flags) = self
                        .task_stop_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
                    {
                        if flags != 0 {
                            *self.task_stop_pending.write(
                                &mut tg_guard,
                                &self.task_tg_owner,
                                &self.tasks,
                                task,
                            ) = 0;
                        }
                        (flags & TASK_STOP_PENDING) != 0
                    } else {
                        false
                    };

                    let mut list = *tg_guard.read(&self.tg_tasks);
                    if self.task_tg_owner.owner_of(&self.tasks, task) == Some(tg) {
                        self.retire_task_cpu(task, tg);
                        list.remove_container(
                            &mut tg_guard,
                            &self.task_tg_owner,
                            &self.tasks,
                            &self.task_tg_links,
                            task,
                        );
                    }
                    *tg_guard.write(&self.tg_tasks) = list;

                    let remaining = list.len();
                    if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                        a.live_tasks.store(remaining, Ordering::Release);
                    }
                    let mut stop_completed_sig = None;
                    if remaining > 0 && was_stop_pending {
                        let st = tg_guard.write(&self.tg_sig_state);
                        if st.stopped & GROUP_STOPPED != 0
                            && st.exiting == 0
                            && !st.exec_task.is_valid()
                        {
                            let left = st.stopped >> GROUP_STOP_COUNT_SHIFT;
                            if left > 0 {
                                st.stopped -= 1 << GROUP_STOP_COUNT_SHIFT;
                                if left == 1 {
                                    stop_completed_sig = Some(st.stop_signal);
                                }
                            }
                        }
                    }
                    let sig_st = *tg_guard.read(&self.tg_sig_state);
                    let group_st = if sig_st.exiting != 0 {
                        Some(sig_st.exit_status)
                    } else {
                        // Linux `exit_signals`: a group signal this thread was offered and has
                        // not taken goes to another sleeper. A sender holds the same lock.
                        let stranded = sig_st.pending.pending_mask().0 & unblocked;
                        self.offer_group_pending(&tg_guard, task, stranded);
                        None
                    };
                    (remaining, group_st, stop_completed_sig)
                } else {
                    (0, None, None)
                };
            // Note: `tg_guard` (LockLevel::ThreadGroupSignal) is now DROPPED.
            // We hold ONLY LockLevel::ProcessTree (70).

            // Wake any group-exit / `execve` de-threading waiter unconditionally
            // whenever a thread leaves this group so `wait_for_group_threads_exit`
            // never misses a transition to `target_remaining`!
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
                && lc.group_exit_wait_queue.is_valid()
            {
                let mut dummy_def = DeferredList::new();
                let _ = self
                    .wait_table
                    .notify(lc.group_exit_wait_queue, 1, thread, &mut dummy_def);
            }

            if remaining == 0 {
                // Collect process groups that could become newly orphaned by this exit
                // (our own pgrp and the pgrps of any alive children) BEFORE marking `tg`
                // zombie and reparenting its children.
                let mut non_orphaned_before: Vec<u32> = Vec::new();
                if let Some(ex_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .copied()
                {
                    let mut consider = |pgid: u32| {
                        if pgid != 0
                            && !non_orphaned_before.contains(&pgid)
                            && !self.is_orphaned_pgrp_locked(&pt_guard, pgid)
                        {
                            non_orphaned_before.push(pgid);
                        }
                    };
                    consider(ex_links.pgid);
                    let mut child = ex_links.children.head;
                    while child.is_valid() {
                        let Some(c_links) = self
                            .tg_tree
                            .read_with(&pt_guard, &self.thread_groups, child)
                            .copied()
                        else {
                            break;
                        };
                        if self.is_alive_locked(&pt_guard, child) {
                            consider(c_links.pgid);
                            if let Some(child_lc) =
                                self.tg_lifecycle
                                    .read_with(&pt_guard, &self.thread_groups, child)
                                && (child_lc.parent_task == task
                                    || !child_lc.parent_task.is_valid())
                            {
                                pdeathsig_children.push(child);
                            }
                        }
                        child = c_links.sibling_links.next;
                    }
                }

                // Transition ThreadGroup to ZOMBIE and record final Linux wstatus.
                let mut exit_signal = SIGCHLD;
                if let Some(lc) =
                    self.tg_lifecycle
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    // Linux `do_group_exit`: the first recorded group status is the
                    // process's, whatever its last thread exits with.
                    group_exited = lc.wait_status_explicit != 0 || group_exiting_status.is_some();
                    if lc.wait_status_explicit != 0 {
                        final_wstatus = lc.wait_status;
                    } else if let Some(group_status) = group_exiting_status {
                        final_wstatus = group_exit_wstatus(group_status);
                        lc.wait_status = final_wstatus;
                    } else {
                        final_wstatus = status.to_wstatus();
                        lc.wait_status = final_wstatus;
                    }
                    lc.state = PROC_STATE_ZOMBIE;
                    lc.wait_event_flags = 0;
                    exit_signal = lc.exit_signal;
                }

                // Reparent any surviving children of `tg` to nearest alive subreaper or init.
                if let Some((reaper_tg, zombie_child_tgid, zombie_child_wstatus, zombie_exit_sig)) =
                    self.reparent_children_locked(&mut pt_guard, tg)
                {
                    // At least one reparented child was already a zombie: notify the new parent!
                    if let Some(reaper_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, reaper_tg)
                        .copied()
                        && reaper_lc.child_wait_queue.is_valid()
                    {
                        let mut dummy_def = DeferredList::new();
                        let _ = self.wait_table.notify(
                            reaper_lc.child_wait_queue,
                            1,
                            thread,
                            &mut dummy_def,
                        );
                    }
                    if zombie_exit_sig > 0 {
                        let (code, st) =
                            ExitStatus::RawWstatus(zombie_child_wstatus).sigchld_code_and_status();
                        let info = make_sigchld_info(zombie_exit_sig, zombie_child_tgid, code, st);
                        reparent_sig_notify = Some((reaper_tg, zombie_exit_sig, info));
                    }
                }

                // POSIX / Linux `kill_orphaned_pgrp`: any candidate pgrp that was NOT
                // orphaned before this exit, IS orphaned now, and has at least one stopped
                // live member must receive `SIGHUP` followed by `SIGCONT` (sent once
                // `ProcessTree` is released).
                for pgid in non_orphaned_before {
                    if self.is_orphaned_pgrp_locked(&pt_guard, pgid)
                        && self.pgrp_has_stopped_member_locked(&pt_guard, pgid)
                    {
                        orphaned_pgrps_to_kill.push(pgid);
                    }
                }

                // Notify our own parent's `child_wait_queue` (LockLevel::WaitQueue = 150 > 70)
                // and schedule `exit_signal` (`SIGCHLD`) delivery once ProcessTree lock drops.
                let parent_tg = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .map_or(Handle::INVALID, |l| l.parent);
                let tracer_tg = self.ptrace_tracer(tg);
                let is_traced = tracer_tg.is_valid();

                // POSIX.1-2001 / Linux `do_notify_parent`: if parent ignores `SIGCHLD`
                // (`SIG_IGN`) or set `SA_NOCLDWAIT` (and child is not traced and uses
                // `SIGCHLD`), auto-reap immediately without adding child CPU time to
                // parent's `RUSAGE_CHILDREN`. `SIG_IGN` also suppresses `SIGCHLD`,
                // whereas `SA_NOCLDWAIT` with a non-`SIG_IGN` handler still delivers
                // `SIGCHLD`.
                let parent_sigchld = if parent_tg.is_valid() && !is_traced && exit_signal == SIGCHLD
                {
                    self.sigaction(parent_tg, SIGCHLD, None, thread).ok()
                } else {
                    None
                };
                let sigchld_ignored = parent_sigchld.is_some_and(|act| act.handler == SIG_IGN);
                let should_auto_reap = parent_sigchld
                    .is_some_and(|act| act.handler == SIG_IGN || (act.flags & SA_NOCLDWAIT) != 0);

                if should_auto_reap {
                    if let Some(lc_mut) =
                        self.tg_lifecycle
                            .write_with(&mut pt_guard, &self.thread_groups, tg)
                    {
                        lc_mut.state = PROC_STATE_REAPED;
                        auto_reap_wqs = (lc_mut.child_wait_queue, lc_mut.group_exit_wait_queue);
                        lc_mut.child_wait_queue = Handle::INVALID;
                        lc_mut.group_exit_wait_queue = Handle::INVALID;
                    }
                    self.unlink_child_locked(&mut pt_guard, parent_tg, tg);
                    if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
                        let mut pending = tg_guard.read(&self.tg_sig_state).pending;
                        while let Some(item) = pending.items.pop_front_container(
                            &mut tg_guard,
                            &self.si_owner,
                            &self.signal_items,
                            &self.si_links,
                        ) {
                            items_to_free.push(item);
                        }
                        let st = tg_guard.write(&self.tg_sig_state);
                        st.pending = PendingSignalQueue::zeroed();
                        auto_reap_sh = st.signal_handlers;
                        st.signal_handlers = Handle::INVALID;
                    }
                    auto_reaped = true;
                }

                if parent_tg.is_valid() {
                    if let Some(parent_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, parent_tg)
                        .copied()
                        && parent_lc.child_wait_queue.is_valid()
                    {
                        let mut dummy_def = DeferredList::new();
                        let _ = self.wait_table.notify(
                            parent_lc.child_wait_queue,
                            1,
                            thread,
                            &mut dummy_def,
                        );
                    }
                    if (!auto_reaped || !sigchld_ignored) && exit_signal > 0 {
                        let (code, st) =
                            ExitStatus::RawWstatus(final_wstatus).sigchld_code_and_status();
                        let info = make_sigchld_info(exit_signal, tgid, code, st);
                        parent_sig_notify = Some((parent_tg, exit_signal, info));
                    }
                }
                if is_traced && tracer_tg != parent_tg {
                    let _ = self.notify_parent_wait_queue_locked(&pt_guard, tracer_tg, thread);
                }

                // Detach any tracees that `tg` was tracing.
                {
                    let mut pmap = self.ptrace.write().unwrap();
                    let to_detach: Vec<(Handle<ThreadGroup>, bool)> = pmap
                        .iter()
                        .filter(|(_, st)| st.tracer == tg)
                        .map(|(&child_tg, st)| (child_tg, (st.options & PTRACE_O_EXITKILL) != 0))
                        .collect();
                    for &(child_tg, _) in &to_detach {
                        pmap.remove(&child_tg);
                    }
                    ptrace_exit_tracees = to_detach;
                }
                true
            } else {
                // Linux `PR_SET_PDEATHSIG` triggers when the parent thread exits, even if
                // sibling threads remain in the parent thread group.
                if let Some(ex_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .copied()
                {
                    let mut child = ex_links.children.head;
                    while child.is_valid() {
                        let Some(c_links) = self
                            .tg_tree
                            .read_with(&pt_guard, &self.thread_groups, child)
                            .copied()
                        else {
                            break;
                        };
                        if self.is_alive_locked(&pt_guard, child)
                            && let Some(child_lc) = self.tg_lifecycle.write_with(
                                &mut pt_guard,
                                &self.thread_groups,
                                child,
                            )
                            && child_lc.parent_task == task
                        {
                            child_lc.parent_task = Handle::INVALID;
                            pdeathsig_children.push(child);
                        }
                        child = c_links.sibling_links.next;
                    }
                }
                if let Some(stop_sig) = stop_completed_sig {
                    parent_stop_notify =
                        self.record_group_stop_report_locked(&mut pt_guard, tg, stop_sig, thread);
                }
                false
            }
        };

        // Free drained task-directed SignalQueueItems and task row with 0 locks held.
        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        self.remove_fp_ext_state_by_handle(task);
        let _ = self.tasks.free(thread, task);

        if auto_reaped {
            if auto_reap_wqs.0.is_valid() {
                let _ = self.wait_table.destroy_queue(auto_reap_wqs.0, thread);
            }
            if auto_reap_wqs.1.is_valid() {
                let _ = self.wait_table.destroy_queue(auto_reap_wqs.1, thread);
            }
            if auto_reap_sh.is_valid() {
                let mut def = DeferredList::new();
                let _ = self.dec_signal_handlers_ref_deferred(auto_reap_sh, thread, &mut def);
                self.drain_deferred_list(&mut def, thread, |_| {});
            }
            self.remove_tgid_index(tgid);
            self.ptrace.write().unwrap().remove(&tg);
            let _ = self.thread_groups.free(thread, tg);
        }

        // Queue `SIGCHLD` (or configured `exit_signal`) with 0 locks held.
        if let Some((reaper_tg, sig, info)) = reparent_sig_notify {
            let _ = self.queue_group_signal(reaper_tg, sig, info, thread);
        }
        if let Some((parent_tg, sig, info)) = parent_sig_notify {
            let _ = self.queue_group_signal(parent_tg, sig, info, thread);
        }
        if let Some((parent_tg, child_tgid, stop_sig)) = parent_stop_notify
            && !self.parent_has_nocldstop(parent_tg, thread)
        {
            let info = make_sigchld_info(SIGCHLD, child_tgid, CLD_STOPPED, stop_sig);
            let _ = self.queue_group_signal(parent_tg, SIGCHLD, info, thread);
        }
        let orphaned_pgrp_signaled = !orphaned_pgrps_to_kill.is_empty();
        for pgid in orphaned_pgrps_to_kill {
            self.kill_orphaned_pgrp(pgid, thread);
        }
        // Handle tracees whose tracer (`tg`) just exited.
        let mut exitkill_signaled = Vec::new();
        for (tracee_tg, exitkill) in ptrace_exit_tracees {
            if exitkill {
                let _ = self.queue_group_signal(tracee_tg, SIGKILL, SigInfo::default(), thread);
                exitkill_signaled.push(tracee_tg);
            }
            self.ptrace_resume_group(tracee_tg);
        }
        // Deliver configured `PR_SET_PDEATHSIG` signals to surviving children of this task.
        let mut pdeathsig_signaled = Vec::new();
        for child_tg in pdeathsig_children {
            let Some(members) = self.thread_group_tasks(child_tg) else {
                continue;
            };
            let mut sent_sigs: Vec<i32> = Vec::new();
            for member in members {
                let sig = self.pdeathsig(member);
                if sig > 0 && !sent_sigs.contains(&sig) {
                    sent_sigs.push(sig);
                }
            }
            let mut queued_any = false;
            for sig in sent_sigs {
                let info = SigInfo {
                    signo: sig,
                    code: SI_KERNEL,
                    ..SigInfo::default()
                };
                if self.queue_group_signal(child_tg, sig, info, thread).is_ok() {
                    queued_any = true;
                }
            }
            if queued_any {
                pdeathsig_signaled.push(child_tg);
            }
        }

        ExitTaskResult {
            task,
            thread_group: tg,
            tid,
            tgid,
            clear_child_tid,
            robust_list_head,
            robust_list_len,
            was_last_in_group: last_in_group,
            wait_status: final_wstatus,
            group_exited,
            orphaned_pgrp_signaled,
            exitkill_signaled,
            pdeathsig_signaled,
        }
    }

    /// Reparent all children of exiting `tg` to the nearest alive subreaper
    /// ancestor or `init` (`pid 1`) while holding `LockLevel::ProcessTree`.
    ///
    /// If any reparented child is already a zombie and a valid new parent exists,
    /// returns `Some((new_parent, zombie_tgid, zombie_wstatus, zombie_exit_signal))`.
    fn reparent_children_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        exiting_tg: Handle<ThreadGroup>,
    ) -> Option<(Handle<ThreadGroup>, u32, i32, i32)> {
        let exiting_links = *self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, exiting_tg)?;
        if exiting_links.children.is_empty() {
            return None;
        }

        // Find target reaper: walk ancestors looking for an alive child subreaper;
        // otherwise fall back to `init_tg` (PID 1) if alive and distinct from `exiting_tg`.
        let new_parent = self.find_reaper_locked(pt_guard, exiting_tg, exiting_links.parent);

        // Detach entire child list from `exiting_tg`.
        let first_child = exiting_links.children.head;
        if let Some(ex) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, exiting_tg)
        {
            ex.children = ListHead::empty();
        }

        let mut reparented_zombie: Option<(u32, i32, i32)> = None;
        let mut cur = first_child;
        while cur.is_valid() {
            let next = self
                .tg_tree
                .read_with(pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.sibling_links.next);

            if let Some(child_links) = self.tg_tree.write_with(pt_guard, &self.thread_groups, cur) {
                child_links.parent = new_parent;
                child_links.sibling_links = ListLinks::unlinked();
            }
            // Linux `reparent_leader`: the new parent waits for it as for any child.
            if let Some(lc) = self
                .tg_lifecycle
                .write_with(pt_guard, &self.thread_groups, cur)
            {
                lc.exit_signal = SIGCHLD;
                lc.parent_task = Handle::INVALID;
            }

            if new_parent.is_valid() {
                self.append_child_locked(pt_guard, new_parent, cur);
                if let Some(child_lc) =
                    self.tg_lifecycle
                        .read_with(pt_guard, &self.thread_groups, cur)
                    && child_lc.state == PROC_STATE_ZOMBIE
                    && (reparented_zombie.is_none()
                        || reparented_zombie.is_some_and(|(_, _, sig)| sig == 0))
                {
                    reparented_zombie =
                        Some((child_lc.tgid, child_lc.wait_status, child_lc.exit_signal));
                }
            }

            cur = next;
        }

        if new_parent.is_valid()
            && let Some((ztgid, zwstatus, zsig)) = reparented_zombie
        {
            Some((new_parent, ztgid, zwstatus, zsig))
        } else {
            None
        }
    }

    pub(super) fn find_reaper_locked(
        &self,
        pt_guard: &GlobalWriteGuard<'_>,
        exiting_tg: Handle<ThreadGroup>,
        mut cur: Handle<ThreadGroup>,
    ) -> Handle<ThreadGroup> {
        let mut hops = 0usize;
        while cur.is_valid() && cur != exiting_tg && hops < 1024 {
            hops += 1;
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(pt_guard, &self.thread_groups, cur)
                && lc.state == PROC_STATE_ALIVE
                && lc.is_child_subreaper != 0
            {
                return cur;
            }
            cur = self
                .tg_tree
                .read_with(pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.parent);
        }

        let init = self.init_thread_group();
        if init.is_valid()
            && init != exiting_tg
            && let Some(lc) = self
                .tg_lifecycle
                .read_with(pt_guard, &self.thread_groups, init)
            && lc.state == PROC_STATE_ALIVE
        {
            return init;
        }
        Handle::INVALID
    }

    pub(crate) fn append_child_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        parent_tg: Handle<ThreadGroup>,
        child_tg: Handle<ThreadGroup>,
    ) {
        let Some(parent_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, parent_tg)
            .copied()
        else {
            return;
        };
        let mut children = parent_links.children;
        let old_tail = children.tail;
        if let Some(c) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, child_tg)
        {
            c.sibling_links.prev = old_tail;
            c.sibling_links.next = Handle::INVALID;
        }
        if old_tail.is_valid() {
            if let Some(t) = self
                .tg_tree
                .write_with(pt_guard, &self.thread_groups, old_tail)
            {
                t.sibling_links.next = child_tg;
            }
        } else {
            children.head = child_tg;
        }
        children.tail = child_tg;
        children.len += 1;
        if let Some(p) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, parent_tg)
        {
            p.children = children;
        }
    }

    pub(crate) fn unlink_child_locked(
        &self,
        pt_guard: &mut GlobalWriteGuard<'_>,
        parent_tg: Handle<ThreadGroup>,
        child_tg: Handle<ThreadGroup>,
    ) {
        let Some(child_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, child_tg)
            .copied()
        else {
            return;
        };
        if !parent_tg.is_valid() {
            return;
        }
        let Some(parent_links) = self
            .tg_tree
            .read_with(pt_guard, &self.thread_groups, parent_tg)
            .copied()
        else {
            return;
        };

        let mut children = parent_links.children;
        let prev = child_links.sibling_links.prev;
        let next = child_links.sibling_links.next;
        if prev.is_valid() {
            if let Some(p) = self.tg_tree.write_with(pt_guard, &self.thread_groups, prev) {
                p.sibling_links.next = next;
            }
        } else if children.head == child_tg {
            children.head = next;
        }
        if next.is_valid() {
            if let Some(n) = self.tg_tree.write_with(pt_guard, &self.thread_groups, next) {
                n.sibling_links.prev = prev;
            }
        } else if children.tail == child_tg {
            children.tail = prev;
        }
        children.len = children.len.saturating_sub(1);

        if let Some(p) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, parent_tg)
        {
            p.children = children;
        }
        if let Some(c) = self
            .tg_tree
            .write_with(pt_guard, &self.thread_groups, child_tg)
        {
            c.parent = Handle::INVALID;
            c.sibling_links = ListLinks::unlinked();
        }
    }
}
