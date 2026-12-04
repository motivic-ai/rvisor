use rvisor_kernel_abi::signal::SS_DISABLE;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::Task;
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread};

use crate::signal::is_valid_signal;
use crate::tables::{SpawnedTask, TaskTables};

use super::{ForkOptions, ThreadCloneOptions};

impl TaskTables {
    /// Spawn a new thread (`CLONE_THREAD`) inside the calling task's
    /// [`ThreadGroup`](rvisor_kernel_core::kind::ThreadGroup), inheriting its shared `SignalHandlers`, `AddressSpace`,
    /// `FdTable`, `FsContext`, `Credentials`, `Namespace`, and `tgid`, while
    /// assigning a unique `tid` and independent per-task `blocked_mask`,
    /// `sigaltstack`, `tpidr_el0` (TLS), `clear_child_tid`, `set_child_tid`,
    /// and a fresh empty `robust_list`.
    pub fn clone_thread_with_options(
        &self,
        parent_owner: &PrivateOwner<Task>,
        options: ThreadCloneOptions,
        thread: &RegisteredThread,
    ) -> Result<SpawnedTask, HostError> {
        let parent_task = parent_owner.handle();
        let parent_meta = self
            .task_meta(thread, parent_task)
            .ok_or(HostError::NotFound)?;
        let tg = parent_meta.thread_group;

        let handles = match options.handles {
            Some(h) => h,
            None => self
                .task_handles(thread, parent_task)
                .ok_or(HostError::NotFound)?,
        };
        let blocked = options
            .blocked_mask
            .unwrap_or_else(|| self.blocked_mask(parent_owner));

        let mut child_regs = options
            .general_regs
            .unwrap_or_else(|| *self.general_regs(parent_owner));
        child_regs.x[0] = 0;
        child_regs.tpidr_el0 = options.tls;
        if let Some(sp) = options.stack_sp {
            child_regs.sp = sp;
        }
        let child_fp = options
            .fp_state
            .unwrap_or_else(|| *self.fp_state(parent_owner));
        let child_fp_ext = if options.fp_state.is_none() {
            self.fp_ext_state(parent_owner)
        } else {
            None
        };

        let mut spawned = self.clone_thread(tg, blocked, thread, handles)?;
        self.set_comm(spawned.task, &self.comm(parent_task));
        self.set_task_identity_flags(spawned.task, self.task_identity_flags(parent_task));
        let _ = self.set_cpu_affinity(spawned.task, self.cpu_affinity(parent_task));
        let _ = self.set_caps(spawned.task, self.caps(parent_task));
        self.set_task_credentials_by_handle(spawned.task, self.task_credentials(parent_owner));
        self.set_task_groups_by_handle(spawned.task, self.task_groups(parent_task));
        *self.general_regs_mut(&mut spawned.owner) = child_regs;
        *self.fp_state_mut(&mut spawned.owner) = child_fp;
        self.set_fp_ext_state(&mut spawned.owner, child_fp_ext);
        {
            let priv_st = self.private_state_mut(&mut spawned.owner);
            priv_st.clear_child_tid = options.clear_child_tid;
            priv_st.set_child_tid = options.set_child_tid;
            priv_st.robust_list_head = 0;
            priv_st.robust_list_len = 0;
            if let Some(ss) = options.sigaltstack {
                priv_st.sigaltstack_sp = ss.sp;
                priv_st.sigaltstack_size = ss.size;
                priv_st.sigaltstack_flags = ss.flags;
            } else {
                priv_st.sigaltstack_sp = 0;
                priv_st.sigaltstack_size = 0;
                priv_st.sigaltstack_flags = SS_DISABLE;
            }
        }

        Ok(spawned)
    }

    /// Spawn a new child process (`ThreadGroup` + leader `Task`) forked from
    /// `parent_owner`, with `pid == tid`, linked into parent's children list
    /// under `LockLevel::ProcessTree`, inheriting `ppid`, `pgid`, `sid`,
    /// cloned or shared `SignalHandlers`, cloned `blocked_mask`, registers
    /// (`x[0] = 0`), FP state, `sigaltstack`, and configured `exit_signal`
    /// (default `SIGCHLD`).
    pub fn fork_process(
        &self,
        parent_owner: &PrivateOwner<Task>,
        options: ForkOptions,
        thread: &RegisteredThread,
    ) -> Result<SpawnedTask, HostError> {
        let parent_task = parent_owner.handle();
        let parent_meta = self
            .task_meta(thread, parent_task)
            .ok_or(HostError::NotFound)?;
        let parent_tg = parent_meta.thread_group;

        let exit_sig = if options.exit_signal == 0 || is_valid_signal(options.exit_signal) {
            options.exit_signal
        } else {
            return Err(HostError::InvalidArgument);
        };

        let blocked = options
            .blocked_mask
            .unwrap_or_else(|| self.blocked_mask(parent_owner));
        let mut child_regs = *self.general_regs(parent_owner);
        child_regs.x[0] = 0;
        if let Some(tls) = options.tls {
            child_regs.tpidr_el0 = tls;
        }
        if let Some(sp) = options.child_sp {
            child_regs.sp = sp;
        }
        let child_fp = *self.fp_state(parent_owner);
        let child_fp_ext = self.fp_ext_state(parent_owner);
        let parent_altstack = self.private_state(parent_owner).signal_stack();

        if options.clone_parent {
            let pt_guard = self.process_tree_lock.read();
            let has_parent = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, parent_tg)
                .is_some_and(|l| l.parent.is_valid());
            if !has_parent {
                return Err(HostError::InvalidArgument);
            }
        }

        let mut spawned = self.clone_process_with_exit_signal(
            parent_tg,
            options.share_sighand,
            options.clear_sighand,
            exit_sig,
            blocked,
            thread,
            options.handles,
        )?;
        self.set_comm(spawned.task, &self.comm(parent_task));
        self.set_task_identity_flags(spawned.task, self.task_identity_flags(parent_task));
        let _ = self.set_cpu_affinity(spawned.task, self.cpu_affinity(parent_task));
        let _ = self.set_caps(spawned.task, self.caps(parent_task));
        self.set_task_credentials_by_handle(spawned.task, self.task_credentials(parent_owner));
        self.set_task_groups_by_handle(spawned.task, self.task_groups(parent_task));
        {
            let mut pt_guard = self.process_tree_lock.write();
            if options.clone_parent {
                let grandparent = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .map_or(Handle::INVALID, |l| l.parent);
                let (inherited_exit_sig, inherited_parent_task) = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, parent_tg)
                    .map_or((exit_sig, Handle::INVALID), |lc| {
                        (lc.exit_signal, lc.parent_task)
                    });
                let target_parent =
                    if grandparent.is_valid() && self.is_alive_locked(&pt_guard, grandparent) {
                        grandparent
                    } else {
                        self.find_reaper_locked(&pt_guard, parent_tg, grandparent)
                    };
                if target_parent.is_valid() && target_parent != parent_tg {
                    self.unlink_child_locked(&mut pt_guard, parent_tg, spawned.thread_group);
                    if let Some(child_links) = self.tg_tree.write_with(
                        &mut pt_guard,
                        &self.thread_groups,
                        spawned.thread_group,
                    ) {
                        child_links.parent = target_parent;
                    }
                    self.append_child_locked(&mut pt_guard, target_parent, spawned.thread_group);
                }
                if let Some(lc) = self.tg_lifecycle.write_with(
                    &mut pt_guard,
                    &self.thread_groups,
                    spawned.thread_group,
                ) {
                    lc.parent_task = inherited_parent_task;
                    lc.exit_signal = inherited_exit_sig;
                }
            } else if let Some(lc) = self.tg_lifecycle.write_with(
                &mut pt_guard,
                &self.thread_groups,
                spawned.thread_group,
            ) {
                lc.parent_task = parent_task;
            }
        }

        *self.general_regs_mut(&mut spawned.owner) = child_regs;
        *self.fp_state_mut(&mut spawned.owner) = child_fp;
        self.set_fp_ext_state(&mut spawned.owner, child_fp_ext);
        {
            let priv_st = self.private_state_mut(&mut spawned.owner);
            priv_st.clear_child_tid = options.clear_child_tid;
            priv_st.set_child_tid = options.set_child_tid;
            // Per Linux fork(2): child does NOT inherit parent's robust futex list.
            priv_st.robust_list_head = 0;
            priv_st.robust_list_len = 0;
            priv_st.sigaltstack_sp = parent_altstack.sp;
            priv_st.sigaltstack_size = parent_altstack.size;
            priv_st.sigaltstack_flags = parent_altstack.flags;
        }

        Ok(spawned)
    }
}
