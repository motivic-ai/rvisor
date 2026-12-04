use core::sync::atomic::Ordering;

use rvisor_kernel_abi::signal::{SIGCHLD, SigSet};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{SignalHandlers, Task, ThreadGroup};
use rvisor_kernel_table::{
    DeferredList, DraftSlot, Handle, ListHead, ListLinks, Plain, PrivateOwner, RegisteredThread,
};

use crate::caps::CapSets;
use crate::creds::TaskCredentials;
use crate::process::{ExitStatus, PROC_STATE_ALIVE, ProcessLifecycleState};
use crate::regs::{TaskFpState, TaskGeneralRegs};
use crate::resources::GroupResources;
use crate::restart::RestartRecord;
use crate::signal::{PendingSignalQueue, SignalActionTable};

use super::{
    GROUP_STOP_COUNT_SHIFT, GROUP_STOPPED, GroupSignalState, ProcessTreeLinks, SpawnedTask,
    TASK_FLAG_ALIVE, TASK_STOP_PENDING, TaskHandleSet, TaskMeta, TaskPrivateState, TaskTables,
    ThreadGroupMeta,
};

impl TaskTables {
    // =========================================================================
    // 1. Process / Task Lifecycle & Process Tree
    // =========================================================================

    /// Spawn the sandbox's initial process (`PID 1` / `TID 1`) with a fresh
    /// `SignalHandlers` table (`SIG_DFL` for all signals).
    pub fn spawn_init_process(
        &self,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let sh = self.alloc_signal_handlers(SignalActionTable::default(), thread)?;
        let spawned =
            self.spawn_process_inner(Handle::INVALID, sh, SIGCHLD, thread, handles, SigSet::EMPTY)?;
        let prev = self.init_tg.load(Ordering::Acquire);
        if !prev.is_valid() || !self.thread_groups.is_live(prev) {
            let _ = self.init_tg.compare_exchange(
                prev,
                spawned.thread_group,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }
        Ok(spawned)
    }

    /// Start a fresh program requested by the sandbox supervisor. PID 1 supplies
    /// resource limits and parentage; the caller supplies fresh files, MM and registers.
    pub fn spawn_exec_process(
        &self,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let parent = self.init_thread_group();
        if !parent.is_valid() || self.is_group_exiting(parent) {
            return Err(HostError::NotFound);
        }
        let handlers = self.alloc_signal_handlers(SignalActionTable::default(), thread)?;
        self.spawn_process_inner(parent, handlers, 0, thread, handles, SigSet::EMPTY)
    }

    /// Spawn a new child process (`ThreadGroup`) under `parent_tg`.
    ///
    /// - When `share_sighand` is `true` (`CLONE_SIGHAND` without `CLONE_THREAD`),
    ///   increments the refcount on `parent_tg`'s [`SignalHandlers`] and shares
    ///   the same row.
    /// - When `share_sighand` is `false` (normal `fork`), snapshots `parent_tg`'s
    ///   actions into a fresh [`SignalHandlers`] row.
    pub fn clone_process(
        &self,
        parent_tg: Handle<ThreadGroup>,
        share_sighand: bool,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        self.clone_process_with_exit_signal(
            parent_tg,
            share_sighand,
            false,
            SIGCHLD,
            inherited_blocked,
            thread,
            handles,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn clone_process_with_exit_signal(
        &self,
        parent_tg: Handle<ThreadGroup>,
        share_sighand: bool,
        clear_sighand: bool,
        exit_signal: i32,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let sh = {
            let tg_guard = self
                .tg_signal_lock
                .read(&self.thread_groups, parent_tg)
                .ok_or(HostError::NotFound)?;
            let parent_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;
            if share_sighand {
                self.inc_signal_handlers_ref(parent_sh)
                    .ok_or(HostError::NotFound)?;
                parent_sh
            } else {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, parent_sh)
                    .ok_or(HostError::NotFound)?;
                let mut copied = *sh_guard.read(&self.sh_actions);
                drop(sh_guard);
                drop(tg_guard);
                if clear_sighand {
                    copied = copied.reset_for_execve();
                }
                self.alloc_signal_handlers(copied, thread)?
            }
        };

        self.spawn_process_inner(
            parent_tg,
            sh,
            exit_signal,
            thread,
            handles,
            inherited_blocked,
        )
    }

    /// Spawn a new thread (`CLONE_THREAD`) inside an existing `ThreadGroup`.
    pub fn clone_thread(
        &self,
        tg: Handle<ThreadGroup>,
        inherited_blocked: SigSet,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
    ) -> Result<SpawnedTask, HostError> {
        let tgid = {
            let pin = thread.pin();
            self.tg_meta
                .get(&pin, &self.thread_groups, tg)
                .ok_or(HostError::NotFound)?
                .tgid
        };
        let tid = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let eff_blocked = inherited_blocked.without_uncatchable();

        let mut task_draft = self.tasks.alloc_draft(thread)?;
        self.init_task_draft(&mut task_draft, tg, tid, tgid, handles, eff_blocked);

        // Validate liveness and exiting state under ProcessTree -> ThreadGroupSignal
        // BEFORE publishing the draft so an aborted `clone_thread` never exposes a
        // transient live task handle.
        let task = {
            let pt_guard = self.process_tree_lock.write();
            let alive = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .is_some_and(|lc| lc.state == PROC_STATE_ALIVE);
            if !alive {
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            }
            let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            };
            // Reject spawning new threads once group exit (`exit_group` / fatal signal)
            // has begun so a concurrent `clone_thread` cannot race past `initiate_group_exit`.
            if tg_guard.read(&self.tg_sig_state).exiting != 0 {
                drop(tg_guard);
                drop(pt_guard);
                drop(task_draft);
                return Err(HostError::NotFound);
            }
            let task = task_draft.publish();
            self.tasks_created.fetch_add(1, Ordering::Release);
            self.waiters.bind_task(task);
            let mut list = *tg_guard.read(&self.tg_tasks);
            list.push_back_container(
                &mut tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                &self.task_tg_links,
                task,
            );
            *tg_guard.write(&self.tg_tasks) = list;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.live_tasks.fetch_add(1, Ordering::AcqRel);
            }
            task
        };

        self.insert_tid_index(tid, task);

        let owner = self
            .task_ownership
            .bind_owner(&self.tasks, task)
            .expect("fresh task must bind PrivateOwner");

        Ok(SpawnedTask {
            task,
            thread_group: tg,
            owner,
            tid,
            tgid,
        })
    }

    pub(crate) fn spawn_process_inner(
        &self,
        parent_tg: Handle<ThreadGroup>,
        sh: Handle<SignalHandlers>,
        exit_signal: i32,
        thread: &RegisteredThread,
        handles: TaskHandleSet,
        inherited_blocked: SigSet,
    ) -> Result<SpawnedTask, HostError> {
        let tid = self.next_tid.fetch_add(1, Ordering::Relaxed);
        let tgid = tid;
        let eff_blocked = inherited_blocked.without_uncatchable();
        let mut resources = if parent_tg.is_valid() {
            self.group_resources(parent_tg)
        } else {
            None
        }
        .unwrap_or_else(GroupResources::linux_default);
        resources.flags &= !crate::resources::GROUP_FLAG_DID_EXEC;

        let mut tg_draft = match self.thread_groups.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                self.release_signal_handlers_direct(sh, thread);
                return Err(e);
            }
        };
        let mut task_draft = match self.tasks.alloc_draft(thread) {
            Ok(d) => d,
            Err(e) => {
                drop(tg_draft);
                self.release_signal_handlers_direct(sh, thread);
                return Err(e);
            }
        };

        let tg_preview = tg_draft.preview_handle();
        let task_preview = task_draft.preview_handle();

        self.tg_meta.init(
            &mut tg_draft,
            ThreadGroupMeta {
                leader: task_preview,
                tgid,
                _pad: 0,
            },
        );
        self.tg_tree.init(
            &mut tg_draft,
            ProcessTreeLinks {
                parent: parent_tg,
                children: ListHead::empty(),
                sibling_links: ListLinks::unlinked(),
                pgid: tgid,
                sid: tgid,
            },
        );
        self.tg_lifecycle.init(
            &mut tg_draft,
            ProcessLifecycleState {
                child_wait_queue: Handle::INVALID,
                group_exit_wait_queue: Handle::INVALID,
                parent_task: Handle::INVALID,
                exit_signal,
                wait_status: 0,
                state: PROC_STATE_ALIVE,
                wait_event_flags: 0,
                stop_signal: 0,
                is_child_subreaper: 0,
                tgid,
                wait_status_explicit: 0,
            },
        );
        self.tg_tasks.init(&mut tg_draft, ListHead::empty());
        self.tg_sig_state.init(
            &mut tg_draft,
            GroupSignalState {
                pending: PendingSignalQueue::zeroed(),
                signal_handlers: sh,
                exec_task: Handle::INVALID,
                exiting: 0,
                exit_status: 0,
                stopped: 0,
                stop_signal: 0,
                stop_continue_epoch: 0,
            },
        );
        self.tg_atomics.init(&tg_draft, |a| {
            a.pending_summary.store(0, Ordering::Relaxed);
            a.signal_handlers_hint.store(sh, Ordering::Relaxed);
            a.group_exiting.store(0, Ordering::Relaxed);
            a.live_tasks.store(1, Ordering::Relaxed);
        });
        self.tg_resources.init(&mut tg_draft, resources);
        self.tg_cpu.init(&tg_draft, |c| {
            c.dead_total.store(0, Ordering::Relaxed);
            c.dead_user.store(0, Ordering::Relaxed);
            c.children_total.store(0, Ordering::Relaxed);
            c.children_user.store(0, Ordering::Relaxed);
        });
        self.tg_itimers.init(&tg_draft, |t| {
            for w in [
                &t.real_expiry,
                &t.real_interval,
                &t.virt_expiry,
                &t.virt_interval,
                &t.prof_expiry,
                &t.prof_interval,
            ] {
                w.store(0, Ordering::Relaxed);
            }
        });

        self.init_task_draft(&mut task_draft, tg_preview, tid, tgid, handles, eff_blocked);

        // Validate parent liveness under `ProcessTree` BEFORE publishing drafts so a live
        // child can never attach to a zombie/reaped parent, and clean up `sh` on abort.
        let (tg, task) = {
            let mut pt_guard = self.process_tree_lock.write();
            let parent_pgid_sid = if parent_tg.is_valid() {
                let parent_alive = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .is_some_and(|lc| lc.state == PROC_STATE_ALIVE);
                if !parent_alive {
                    drop(pt_guard);
                    drop(task_draft);
                    drop(tg_draft);
                    self.release_signal_handlers_direct(sh, thread);
                    return Err(HostError::NotFound);
                }
                let Some(parent_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .copied()
                else {
                    drop(pt_guard);
                    drop(task_draft);
                    drop(tg_draft);
                    self.release_signal_handlers_direct(sh, thread);
                    return Err(HostError::NotFound);
                };
                Some((parent_links.pgid, parent_links.sid))
            } else {
                None
            };

            let tg = tg_draft.publish();
            let task = task_draft.publish();
            self.tasks_created.fetch_add(1, Ordering::Release);
            debug_assert_eq!(tg, tg_preview);
            debug_assert_eq!(task, task_preview);

            self.waiters.bind_task(task);

            if let Some((pgid, sid)) = parent_pgid_sid {
                if let Some(child_links) =
                    self.tg_tree
                        .write_with(&mut pt_guard, &self.thread_groups, tg)
                {
                    child_links.pgid = pgid;
                    child_links.sid = sid;
                }
                self.append_child_locked(&mut pt_guard, parent_tg, tg);
            }

            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .expect("fresh thread group must lock");
            let mut list = *tg_guard.read(&self.tg_tasks);
            list.push_back_container(
                &mut tg_guard,
                &self.task_tg_owner,
                &self.tasks,
                &self.task_tg_links,
                task,
            );
            *tg_guard.write(&self.tg_tasks) = list;
            (tg, task)
        };

        self.insert_tgid_index(tgid, tg);
        self.insert_tid_index(tid, task);

        let owner = self
            .task_ownership
            .bind_owner(&self.tasks, task)
            .expect("fresh task must bind PrivateOwner");

        Ok(SpawnedTask {
            task,
            thread_group: tg,
            owner,
            tid,
            tgid,
        })
    }

    fn init_task_draft(
        &self,
        draft: &mut DraftSlot<'_, Task>,
        tg: Handle<ThreadGroup>,
        tid: u32,
        tgid: u32,
        handles: TaskHandleSet,
        blocked: SigSet,
    ) {
        self.task_meta.init(
            draft,
            TaskMeta {
                thread_group: tg,
                tid,
                tgid,
            },
        );
        self.task_handles.init(draft, |h| {
            h.address_space
                .store(handles.address_space, Ordering::Relaxed);
            h.fd_table.store(handles.fd_table, Ordering::Relaxed);
            h.fs_context.store(handles.fs_context, Ordering::Relaxed);
            h.credentials.store(handles.credentials, Ordering::Relaxed);
            h.namespace.store(handles.namespace, Ordering::Relaxed);
        });
        self.task_atomics.init(draft, |a| {
            a.pending_summary.store(0, Ordering::Relaxed);
            a.blocked_mask.store(blocked.0, Ordering::Relaxed);
            a.held_mask.store(blocked.0, Ordering::Relaxed);
            a.state_flags.store(TASK_FLAG_ALIVE, Ordering::Relaxed);
            a.exit_code.store(0, Ordering::Relaxed);
            a.robust_list_head.store(0, Ordering::Relaxed);
            a.robust_list_len.store(0, Ordering::Relaxed);
        });
        self.task_general_regs
            .init(draft, TaskGeneralRegs::zeroed());
        self.task_fp_state.init(draft, TaskFpState::zeroed());
        self.task_restart.init(draft, RestartRecord::zeroed());
        let mut priv_state = TaskPrivateState::initial();
        priv_state.blocked_mask = blocked.0;
        self.task_private.init(draft, priv_state);
        self.task_tg_links.init(draft, ListLinks::unlinked());
        self.task_pending.init(draft, PendingSignalQueue::zeroed());
        self.task_stop_pending.init(draft, 0);
        self.task_identity.init(draft, |id| {
            id.comm_lo.store(0, Ordering::Relaxed);
            id.comm_hi.store(0, Ordering::Relaxed);
            id.pdeathsig.store(0, Ordering::Relaxed);
            id.flags.store(0, Ordering::Relaxed);
            id.cpu_affinity.store(0, Ordering::Relaxed);
        });
        self.task_caps.init(draft, |c| {
            c.effective
                .store(CapSets::ROOT.effective, Ordering::Relaxed);
            c.permitted
                .store(CapSets::ROOT.permitted, Ordering::Relaxed);
            c.inheritable
                .store(CapSets::ROOT.inheritable, Ordering::Relaxed);
            c.bounding.store(CapSets::ROOT.bounding, Ordering::Relaxed);
            c.ambient.store(CapSets::ROOT.ambient, Ordering::Relaxed);
        });
        self.task_creds.init(draft, |c| {
            c.store(TaskCredentials::ROOT, Ordering::Relaxed);
        });
        self.task_cpu.init(draft, |c| {
            c.total.store(0, Ordering::Relaxed);
            c.user.store(0, Ordering::Relaxed);
        });
    }

    /// Exit a task cleanly, freeing its private pending signal queue and
    /// unlinking it from its [`ThreadGroup`].
    ///
    /// When this is the last live task in the thread group, transitions the
    /// group to zombie (`wstatus = (exit_code & 0xff) << 8`), reparents any
    /// surviving children to init/subreaper, wakes the parent's `wait4` queue,
    /// and delivers `exit_signal` (`SIGCHLD`).
    ///
    /// Returns `true` if this was the last live task in the thread group.
    pub fn exit_task(
        &self,
        owner: PrivateOwner<Task>,
        exit_code: i32,
        thread: &RegisteredThread,
    ) -> bool {
        self.exit_task_with_status(owner, ExitStatus::Normal(exit_code), thread)
            .was_last_in_group
    }

    /// Initiate group exit (`exit_group` or fatal signal), recording `exit_status`
    /// and waking all sibling tasks in `tg` that are blocked in interruptible waits.
    pub fn initiate_group_exit(&self, tg: Handle<ThreadGroup>, exit_status: i32) {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return;
        };
        {
            let st = tg_guard.write(&self.tg_sig_state);
            if st.exiting == 0 {
                st.exiting = 1;
                st.exit_status = exit_status;
            }
        }
        if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
            a.group_exiting.store(1, Ordering::Release);
        }
        let head = tg_guard.read(&self.tg_tasks).head;
        let mut cur = head;
        while cur.is_valid() {
            let next = self
                .task_tg_links
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            if self
                .task_stop_pending
                .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .is_ok_and(|&f| f != 0)
            {
                *self.task_stop_pending.write(
                    &mut tg_guard,
                    &self.task_tg_owner,
                    &self.tasks,
                    cur,
                ) = 0;
            }
            let _ = self.waiters.wake_signal(cur);
            cur = next;
        }
    }

    /// Claim `tg` for a multi-threaded `execve` by `task` under `tg_signal_lock`
    /// (Linux `signal_struct::group_exec_task`). Returns `false` if another thread
    /// already claimed `tg` or the group is already exiting.
    pub fn begin_group_exec(&self, tg: Handle<ThreadGroup>, task: Handle<Task>) -> bool {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return false;
        };
        let st = tg_guard.write(&self.tg_sig_state);
        if st.exiting != 0 || st.exec_task.is_valid() {
            return false;
        }
        st.exec_task = task;
        true
    }

    /// Release the `execve` claim on `tg` once de-threading completes or aborts.
    /// Returns `true` if a claim was active and cleared.
    pub fn end_group_exec(&self, tg: Handle<ThreadGroup>) -> bool {
        let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
            return false;
        };
        let st = tg_guard.write(&self.tg_sig_state);
        if !st.exec_task.is_valid() {
            return false;
        }
        st.exec_task = Handle::INVALID;
        // If a stop started before de-threading, recompute the remaining count from
        // the live threads still marked `TASK_STOP_PENDING` so the surviving exec
        // owner completes the stop once it stops.
        if st.stopped & GROUP_STOPPED != 0 {
            let mut remaining_pending = 0u32;
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                if self
                    .task_stop_pending
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .is_ok_and(|&f| (f & TASK_STOP_PENDING) != 0)
                {
                    remaining_pending += 1;
                }
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            let st = tg_guard.write(&self.tg_sig_state);
            let low = st.stopped & ((1 << GROUP_STOP_COUNT_SHIFT) - 1);
            st.stopped = low | (remaining_pending << GROUP_STOP_COUNT_SHIFT);
        }
        true
    }

    /// The task currently claiming `tg` for `execve`, if any.
    pub fn group_exec_task(&self, tg: Handle<ThreadGroup>) -> Option<Handle<Task>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let task = tg_guard.read(&self.tg_sig_state).exec_task;
        task.is_valid().then_some(task)
    }

    /// Reap an exited [`ThreadGroup`], unlinking it from the process tree,
    /// draining group-pending signals, destroying its lifecycle wait queues,
    /// and releasing its [`SignalHandlers`] ref onto `deferred` if the refcount
    /// reaches zero.
    pub fn reap_thread_group(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<bool, HostError> {
        let mut items_to_free = Vec::new();
        let (old_sh, wqs_to_destroy, tgid_to_remove) = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .copied()
            else {
                return Ok(false);
            };
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                return Ok(false);
            };
            // Refuse double-reap (`PROC_STATE_REAPED`) and refuse reaping a live
            // thread group (`PROC_STATE_ALIVE`) whose tasks have not exited/reparented.
            if lc.state != crate::process::PROC_STATE_ZOMBIE {
                return Ok(false);
            }
            let tgid_to_remove = lc.tgid;
            let wqs_to_destroy = (lc.child_wait_queue, lc.group_exit_wait_queue);
            lc.child_wait_queue = Handle::INVALID;
            lc.group_exit_wait_queue = Handle::INVALID;
            lc.state = crate::process::PROC_STATE_REAPED;
            // Unlink from parent's children list.
            if links.parent.is_valid() {
                self.unlink_child_locked(&mut pt_guard, links.parent, tg);
            }

            let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) else {
                return Ok(false);
            };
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
            let old_sh = st.signal_handlers;
            st.signal_handlers = Handle::INVALID;
            (old_sh, wqs_to_destroy, tgid_to_remove)
        };

        for item in items_to_free {
            let _ = self.signal_items.free(thread, item);
        }
        if wqs_to_destroy.0.is_valid() {
            let _ = self.wait_table.destroy_queue(wqs_to_destroy.0, thread);
        }
        if wqs_to_destroy.1.is_valid() {
            let _ = self.wait_table.destroy_queue(wqs_to_destroy.1, thread);
        }
        if old_sh.is_valid() {
            self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred)?;
        }
        if tgid_to_remove != 0 {
            self.remove_tgid_index(tgid_to_remove);
        }
        Ok(self.thread_groups.free(thread, tg))
    }
}
