use core::sync::atomic::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;

use rvisor_kernel_abi::signal::{SIGKILL, SigSet};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{SignalHandlers, Task, ThreadGroup};
use rvisor_kernel_table::{
    DeferredList, Handle, PrivateOwner, QuiescenceDomain, RegisteredThread, TableConfig,
    held_lock_count,
};

use crate::creds::TaskCredentials;
use crate::process::{ExitStatus, PROC_STATE_ALIVE, PROC_STATE_ZOMBIE};
use crate::regs::{FpExtState, TaskFpState, TaskGeneralRegs};
use crate::resources::TASK_COMM_LEN;
use crate::restart::RestartRecord;
use crate::signal::{PlainSigAction, QueuedSigInfo, SignalActionTable, is_rt_signal};
use crate::tables::{
    TASK_FLAG_ALIVE, TASK_FLAG_EXITING, TaskHandleSet, TaskPrivateState, TaskTables,
};

use super::{
    RestoredTaskTree, SignalHandlersSnapshot, TaskResourceIds, TaskSnapshot, TaskTreeSnapshot,
    TaskTreeSnapshotError, ThreadGroupLifecycleSnapshot, ThreadGroupSnapshot,
};

struct TreeNodeCapture {
    tg: Handle<ThreadGroup>,
    tgid: u32,
    parent_tgid: u32,
    pgid: u32,
    sid: u32,
    lifecycle: ThreadGroupLifecycleSnapshot,
    wait_event_flags: u32,
    exit_signal: i32,
    is_child_subreaper: bool,
    child_tgids: Vec<u32>,
}

struct PendingTaskCapture {
    task: Handle<Task>,
    tid: u32,
    tgid: u32,
    comm: [u8; TASK_COMM_LEN],
    pdeathsig: i32,
    cpu_affinity: u64,
    handles: TaskHandleSet,
    general_regs: TaskGeneralRegs,
    fp_state: TaskFpState,
    fp_ext: Option<FpExtState>,
    private_state: TaskPrivateState,
    restart: RestartRecord,
    ptrace_resume_sig: i32,
    credentials: TaskCredentials,
    groups: Vec<u32>,
    task_pending: Vec<QueuedSigInfo>,
}

impl TaskTables {
    /// Capture the entire multi-process and multi-thread process tree rooted at
    /// [`Self::init_thread_group`] with the world stopped (`held_lock_count() == 0`).
    ///
    /// - `live_owners` must supply `(Handle<Task>, &PrivateOwner<Task>)` for
    ///   every live task currently present in the process tree.
    /// - `resolve_resources` maps each live task's `(Handle<Task>, TaskHandleSet)`
    ///   to portable [`TaskResourceIds`] (for example `|_, h| TaskResourceIds::from_handle_set(h)`).
    pub fn capture_task_tree_snapshot(
        &self,
        thread: &RegisteredThread,
        live_owners: &[(Handle<Task>, &PrivateOwner<Task>)],
        resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        // Index caller-provided live task owners and reject mismatches/duplicates.
        let mut owner_map: HashMap<Handle<Task>, &PrivateOwner<Task>> =
            HashMap::with_capacity(live_owners.len());
        for &(handle, owner) in live_owners {
            if owner.handle() != handle {
                return Err(TaskTreeSnapshotError::Validation(
                    "live_owners entry handle does not match PrivateOwner::handle()",
                ));
            }
            if owner_map.insert(handle, owner).is_some() {
                let tid = self.task_meta(thread, handle).map_or(0, |m| m.tid);
                return Err(TaskTreeSnapshotError::DuplicateTaskOwner { tid });
            }
        }

        let snapshot = self.capture_task_tree_snapshot_inner(
            thread,
            |cur, tid, tgid| {
                let owner = *owner_map
                    .get(&cur)
                    .ok_or(TaskTreeSnapshotError::MissingTaskOwner { tid, tgid })?;
                Ok((
                    *self.general_regs(owner),
                    *self.fp_state(owner),
                    self.fp_ext_state(owner),
                    *self.private_state(owner),
                    *self.restart_record(owner),
                ))
            },
            resolve_resources,
        )?;

        if owner_map.len() != snapshot.tasks.len() {
            return Err(TaskTreeSnapshotError::Validation(
                "live_owners contains extra task handles not present in the process tree",
            ));
        }
        Ok(snapshot)
    }

    /// Capture the entire multi-process and multi-thread process tree rooted at
    /// [`Self::init_thread_group`] while every live task is parked under stop-the-world
    /// (`held_lock_count() == 0`).
    /// The caller must exclude host job-control senders throughout this capture.
    ///
    /// Unlike [`Self::capture_task_tree_snapshot`], callers do not need to supply
    /// `&PrivateOwner<Task>` references (which remain on each parked task thread's stack);
    /// each live task's private state is temporarily claimed via [`Self::try_claim_task`].
    pub fn capture_task_tree_snapshot_stopped(
        &self,
        thread: &RegisteredThread,
        resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        self.capture_task_tree_snapshot_inner(
            thread,
            |cur, tid, tgid| {
                let claim = self
                    .try_claim_task(cur)
                    .ok_or(TaskTreeSnapshotError::MissingTaskOwner { tid, tgid })?;
                Ok((
                    *self.general_regs_claimed(&claim),
                    *self.fp_state_claimed(&claim),
                    self.fp_ext_state_claimed(&claim),
                    *self.private_state_claimed(&claim),
                    *self.restart_record_claimed(&claim),
                ))
            },
            resolve_resources,
        )
    }

    fn capture_task_tree_snapshot_inner(
        &self,
        thread: &RegisteredThread,
        mut read_private: impl FnMut(
            Handle<Task>,
            u32,
            u32,
        ) -> Result<
            (
                TaskGeneralRegs,
                TaskFpState,
                Option<FpExtState>,
                TaskPrivateState,
                RestartRecord,
            ),
            TaskTreeSnapshotError,
        >,
        mut resolve_resources: impl FnMut(Handle<Task>, TaskHandleSet) -> TaskResourceIds,
    ) -> Result<TaskTreeSnapshot, TaskTreeSnapshotError> {
        let held = held_lock_count();
        if held != 0 {
            return Err(TaskTreeSnapshotError::LocksHeld(held));
        }
        if self.exiting_in_flight() != 0 {
            return Err(TaskTreeSnapshotError::UnsupportedState {
                tgid: 0,
                reason: "one or more tasks are currently exiting in flight",
            });
        }

        let init_tg = self.init_thread_group();
        if !init_tg.is_valid() || !self.thread_groups.is_live(init_tg) {
            return Err(TaskTreeSnapshotError::MissingInitThreadGroup);
        }

        // Phase 1: Walk the full process tree under `LockLevel::ProcessTree` (read).
        let (init_tgid, tree_nodes) = {
            let pt_guard = self.process_tree_lock.read();
            let pin = thread.pin();
            let mut visited = HashSet::new();
            let mut queue = VecDeque::new();
            let mut nodes = Vec::new();

            let init_meta = self
                .tg_meta
                .get(&pin, &self.thread_groups, init_tg)
                .ok_or(TaskTreeSnapshotError::MissingInitThreadGroup)?;
            let init_tgid = init_meta.tgid;

            visited.insert(init_tg);
            queue.push_back((init_tg, 0u32));

            while let Some((tg, parent_tgid)) = queue.pop_front() {
                let meta = self.tg_meta.get(&pin, &self.thread_groups, tg).ok_or(
                    TaskTreeSnapshotError::UnsupportedState {
                        tgid: 0,
                        reason: "thread group disappeared during capture",
                    },
                )?;
                let tgid = meta.tgid;
                let links = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid,
                        reason: "thread group tree links missing during capture",
                    })?;
                let lc = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid,
                        reason: "thread group lifecycle missing during capture",
                    })?;

                let lifecycle = match lc.state {
                    PROC_STATE_ALIVE => ThreadGroupLifecycleSnapshot::Alive,
                    PROC_STATE_ZOMBIE => ThreadGroupLifecycleSnapshot::Zombie {
                        wait_status: lc.wait_status,
                    },
                    _ => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "thread group is already reaped or in unknown lifecycle state",
                        });
                    }
                };

                if tg == init_tg {
                    if links.parent.is_valid() {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "init thread group has a parent",
                        });
                    }
                    if !matches!(lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "init thread group is not alive",
                        });
                    }
                }

                let mut child_tgids = Vec::with_capacity(links.children.len() as usize);
                let mut cur = links.children.head;
                while cur.is_valid() {
                    if !visited.insert(cur) {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "cycle detected in process tree children list",
                        });
                    }
                    let child_tgid = self
                        .tg_meta
                        .get(&pin, &self.thread_groups, cur)
                        .ok_or(TaskTreeSnapshotError::UnsupportedState {
                            tgid,
                            reason: "child thread group disappeared during capture",
                        })?
                        .tgid;
                    child_tgids.push(child_tgid);
                    queue.push_back((cur, tgid));
                    cur = self
                        .tg_tree
                        .read_with(&pt_guard, &self.thread_groups, cur)
                        .map_or(Handle::INVALID, |l| l.sibling_links.next);
                }

                nodes.push(TreeNodeCapture {
                    tg,
                    tgid,
                    parent_tgid,
                    pgid: links.pgid,
                    sid: links.sid,
                    lifecycle,
                    wait_event_flags: lc.wait_event_flags,
                    exit_signal: lc.exit_signal,
                    is_child_subreaper: lc.is_child_subreaper != 0,
                    child_tgids,
                });
            }

            (init_tgid, nodes)
        };
        debug_assert_eq!(held_lock_count(), 0);

        // Phase 2: Capture each ThreadGroup's signals, handlers, resources, and member Tasks.
        let mut sighand_ids: HashMap<Handle<SignalHandlers>, u32> = HashMap::new();
        let mut signal_handlers: Vec<SignalHandlersSnapshot> = Vec::new();
        let mut thread_groups: Vec<ThreadGroupSnapshot> = Vec::with_capacity(tree_nodes.len());
        let mut tasks: Vec<TaskSnapshot> = Vec::new();

        for node in tree_nodes {
            let (tg_snap, pending_tasks) = {
                let tg_guard = self
                    .tg_signal_lock
                    .write(&self.thread_groups, node.tg)
                    .ok_or(TaskTreeSnapshotError::UnsupportedState {
                        tgid: node.tgid,
                        reason: "thread group disappeared during capture",
                    })?;
                let sig = *tg_guard.read(&self.tg_sig_state);

                if matches!(node.lifecycle, ThreadGroupLifecycleSnapshot::Alive) {
                    if sig.exiting != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is exiting",
                        });
                    }
                    if sig.exec_task.is_valid() {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is in execve de-threading",
                        });
                    }
                    if sig.stopped != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group is stopped by a job-control signal",
                        });
                    }
                    if (sig.pending.pending_mask().0 & SigSet::of(SIGKILL).0) != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "thread group has pending SIGKILL",
                        });
                    }
                }

                // Deduplicate `SignalHandlers` table (`CLONE_SIGHAND` sharing).
                let sighand_id = if let Some(&id) = sighand_ids.get(&sig.signal_handlers) {
                    id
                } else {
                    let sh_guard = self
                        .sh_lock
                        .read(&self.signal_handlers, sig.signal_handlers)
                        .ok_or(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "signal handlers table missing during capture",
                        })?;
                    let default = PlainSigAction::default_action();
                    let actions: Vec<(i32, PlainSigAction)> = sh_guard
                        .read(&self.sh_actions)
                        .actions
                        .iter()
                        .enumerate()
                        .filter(|&(_, act)| *act != default)
                        .map(|(idx, act)| (idx as i32 + 1, *act))
                        .collect();
                    drop(sh_guard);

                    let id = signal_handlers.len() as u32;
                    sighand_ids.insert(sig.signal_handlers, id);
                    signal_handlers.push(SignalHandlersSnapshot {
                        sighand_id: id,
                        actions,
                    });
                    id
                };

                let resources = *tg_guard.read(&self.tg_resources);
                // Zombies never deliver signals; omit any stale group_pending entries.
                let group_pending = match node.lifecycle {
                    ThreadGroupLifecycleSnapshot::Alive => {
                        self.pending_infos_locked(&tg_guard, &sig.pending, thread)
                    }
                    ThreadGroupLifecycleSnapshot::Zombie { .. } => Vec::new(),
                };

                let tasks_head = *tg_guard.read(&self.tg_tasks);
                let mut member_tids = Vec::with_capacity(tasks_head.len() as usize);
                let mut pending_tasks = Vec::with_capacity(tasks_head.len() as usize);

                let mut cur = tasks_head.head;
                while cur.is_valid() {
                    let meta = self.task_meta(thread, cur).ok_or(
                        TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task metadata missing during capture",
                        },
                    )?;
                    let task_atomics = self.task_atomics.get_guarded(&self.tasks, cur).ok_or(
                        TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task atomics missing during capture",
                        },
                    )?;
                    let task_flags = task_atomics.state_flags.load(Ordering::Acquire);
                    if (task_flags & TASK_FLAG_EXITING) != 0 || (task_flags & TASK_FLAG_ALIVE) == 0
                    {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task is exiting or not alive",
                        });
                    }
                    let ptrace_resume_sig = task_atomics.ptrace_resume_sig.load(Ordering::Acquire);
                    if ptrace_resume_sig == SIGKILL {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task has pending ptrace SIGKILL",
                        });
                    }
                    let task_queue = *self
                        .task_pending
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_err(|_| TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task pending queue inaccessible during capture",
                        })?;
                    if (task_queue.pending_mask().0 & SigSet::of(SIGKILL).0) != 0 {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task has pending SIGKILL",
                        });
                    }
                    let (general_regs, fp_state, fp_ext, mut private_state, restart) =
                        read_private(cur, meta.tid, node.tgid)?;
                    if !restart.pinned_wait_queue.is_invalid()
                        || !restart.pinned_fd0.is_invalid()
                        || !restart.pinned_fd1.is_invalid()
                    {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "task RestartRecord holds unmapped pinned handles",
                        });
                    }
                    let task_pending = self.pending_infos_locked(&tg_guard, &task_queue, thread);
                    private_state.deferred = DeferredList::new();

                    member_tids.push(meta.tid);
                    pending_tasks.push(PendingTaskCapture {
                        task: cur,
                        tid: meta.tid,
                        tgid: meta.tgid,
                        comm: self.comm(cur),
                        pdeathsig: self.pdeathsig(cur),
                        cpu_affinity: self.cpu_affinity(cur),
                        handles: self.task_handles(thread, cur).unwrap_or_default(),
                        general_regs,
                        fp_state,
                        fp_ext,
                        private_state,
                        restart,
                        ptrace_resume_sig,
                        credentials: self
                            .task_credentials_by_handle(thread, cur)
                            .unwrap_or(TaskCredentials::ROOT),
                        groups: self.task_groups(cur),
                        task_pending,
                    });

                    cur = self
                        .task_tg_links
                        .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                        .map_or(Handle::INVALID, |l| l.next);
                }

                match node.lifecycle {
                    ThreadGroupLifecycleSnapshot::Alive if member_tids.is_empty() => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "alive thread group has zero live tasks",
                        });
                    }
                    ThreadGroupLifecycleSnapshot::Zombie { .. } if !member_tids.is_empty() => {
                        return Err(TaskTreeSnapshotError::UnsupportedState {
                            tgid: node.tgid,
                            reason: "zombie thread group still has live tasks",
                        });
                    }
                    _ => {}
                }

                let tg_snap = ThreadGroupSnapshot {
                    tgid: node.tgid,
                    parent_tgid: node.parent_tgid,
                    pgid: node.pgid,
                    sid: node.sid,
                    sighand_id,
                    lifecycle: node.lifecycle,
                    wait_event_flags: node.wait_event_flags,
                    exit_signal: node.exit_signal,
                    is_child_subreaper: node.is_child_subreaper,
                    dumpable: resources.dumpable,
                    limits: resources.limits,
                    group_pending,
                    member_tids,
                    child_tgids: node.child_tgids,
                };
                (tg_snap, pending_tasks)
            };
            // `tg_guard` is dropped before invoking caller's `resolve_resources` closure.
            debug_assert_eq!(held_lock_count(), 0);

            thread_groups.push(tg_snap);
            for pt in pending_tasks {
                let resources = resolve_resources(pt.task, pt.handles);
                tasks.push(TaskSnapshot {
                    tid: pt.tid,
                    tgid: pt.tgid,
                    comm: pt.comm,
                    pdeathsig: pt.pdeathsig,
                    cpu_affinity: pt.cpu_affinity,
                    resources,
                    general_regs: pt.general_regs,
                    fp_state: pt.fp_state,
                    fp_ext: pt.fp_ext,
                    private_state: pt.private_state,
                    restart: pt.restart,
                    ptrace_resume_sig: pt.ptrace_resume_sig,
                    credentials: pt.credentials,
                    groups: pt.groups,
                    task_pending: pt.task_pending,
                });
            }
        }

        let snapshot = TaskTreeSnapshot {
            init_tgid,
            next_tid: self.next_tid.load(Ordering::Relaxed),
            sandbox_epoch: self.sandbox_epoch(),
            snapshot_clocks: self.capture_snapshot_clocks(),
            signal_handlers,
            thread_groups,
            tasks,
        };
        snapshot.validate()?;
        debug_assert_eq!(held_lock_count(), 0);
        Ok(snapshot)
    }

    /// Reconstruct a fresh [`TaskTables`] from a validated [`TaskTreeSnapshot`],
    /// preserving exact `tgid`/`tid`/`pgid`/`sid`/parent-child links,
    /// `CLONE_SIGHAND` sharing, unreaped zombie `wstatus`/`exit_signal`,
    /// registers, FP state, `TaskPrivateState`, `RestartRecord`, pending
    /// signals, `next_tid`, `ClockRebase`, and `sandbox_epoch`.
    ///
    /// Enforces `held_lock_count() == 0` at entry and exit.
    pub fn restore_task_tree_snapshot(
        quiescence: Arc<QuiescenceDomain>,
        config: TableConfig,
        thread: &RegisteredThread,
        snapshot: &TaskTreeSnapshot,
        mut resolve_handles: impl FnMut(u32, TaskResourceIds) -> TaskHandleSet,
    ) -> Result<RestoredTaskTree, TaskTreeSnapshotError> {
        let held = held_lock_count();
        if held != 0 {
            return Err(TaskTreeSnapshotError::LocksHeld(held));
        }

        snapshot.validate()?;

        let tables = Arc::new(TaskTables::with_config(quiescence, config)?);
        let max_rt_needed = snapshot
            .thread_groups
            .iter()
            .map(|tg| {
                tg.group_pending
                    .iter()
                    .filter(|info| is_rt_signal(info.signo))
                    .count() as u32
            })
            .chain(snapshot.tasks.iter().map(|t| {
                t.task_pending
                    .iter()
                    .filter(|info| is_rt_signal(info.signo))
                    .count() as u32
            }))
            .max()
            .unwrap_or(0);
        if max_rt_needed > tables.max_rt_pending() {
            tables.set_max_rt_pending(max_rt_needed);
        }
        tables
            .clock_rebase()
            .rebase_from_snapshot(snapshot.snapshot_clocks);
        tables.sync_sandbox_epoch(snapshot.sandbox_epoch);

        // 1. Allocate deduplicated `SignalHandlers` rows (each starts with refcount = 1).
        let mut sighand_handles: HashMap<u32, Handle<SignalHandlers>> =
            HashMap::with_capacity(snapshot.signal_handlers.len());
        let mut sighand_assigned: HashMap<u32, usize> =
            HashMap::with_capacity(snapshot.signal_handlers.len());
        for sh_snap in &snapshot.signal_handlers {
            let mut action_table = SignalActionTable::default();
            for &(signo, act) in &sh_snap.actions {
                action_table.set(signo, act.to_abi());
            }
            let handle = tables.alloc_signal_handlers(action_table, thread)?;
            sighand_handles.insert(sh_snap.sighand_id, handle);
            sighand_assigned.insert(sh_snap.sighand_id, 0);
        }

        // 2. Index snapshots and compute topological parent-before-child order.
        let tg_by_id: HashMap<u32, &ThreadGroupSnapshot> = snapshot
            .thread_groups
            .iter()
            .map(|tg| (tg.tgid, tg))
            .collect();
        let task_by_tid: HashMap<u32, &TaskSnapshot> =
            snapshot.tasks.iter().map(|t| (t.tid, t)).collect();

        let mut topo_order = Vec::with_capacity(snapshot.thread_groups.len());
        topo_order.push(snapshot.init_tgid);
        let mut cursor = 0usize;
        while cursor < topo_order.len() {
            let cur_tgid = topo_order[cursor];
            cursor += 1;
            for &child_tgid in &tg_by_id[&cur_tgid].child_tgids {
                topo_order.push(child_tgid);
            }
        }
        debug_assert_eq!(topo_order.len(), snapshot.thread_groups.len());

        // 3. Reconstruct each ThreadGroup and its member Tasks in topological order.
        let mut restored_tgs: HashMap<u32, Handle<ThreadGroup>> =
            HashMap::with_capacity(snapshot.thread_groups.len());
        let mut restored_tasks: HashMap<u32, (Handle<Task>, PrivateOwner<Task>)> =
            HashMap::with_capacity(snapshot.tasks.len());

        for tgid in topo_order {
            let tg_snap = tg_by_id[&tgid];
            let sh = sighand_handles[&tg_snap.sighand_id];
            let assigned = sighand_assigned.get_mut(&tg_snap.sighand_id).unwrap();
            if *assigned > 0 {
                tables
                    .inc_signal_handlers_ref(sh)
                    .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
            }
            *assigned += 1;

            let parent_tg = if tg_snap.parent_tgid == 0 {
                Handle::INVALID
            } else {
                restored_tgs[&tg_snap.parent_tgid]
            };

            match tg_snap.lifecycle {
                ThreadGroupLifecycleSnapshot::Alive => {
                    let leader_is_member = tg_snap.member_tids.contains(&tg_snap.tgid);
                    let (leader_handles, leader_blocked) = if leader_is_member {
                        let leader_snap = task_by_tid[&tg_snap.tgid];
                        (
                            resolve_handles(leader_snap.tid, leader_snap.resources),
                            SigSet(leader_snap.private_state.blocked_mask).without_uncatchable(),
                        )
                    } else {
                        (TaskHandleSet::default(), SigSet::EMPTY)
                    };

                    tables.next_tid.store(tg_snap.tgid, Ordering::Relaxed);
                    let mut spawned = tables.spawn_process_inner(
                        parent_tg,
                        sh,
                        tg_snap.exit_signal,
                        thread,
                        leader_handles,
                        leader_blocked,
                    )?;
                    let tg = spawned.thread_group;
                    if tg_snap.parent_tgid == 0 {
                        tables.init_tg.store(tg, Ordering::Release);
                    }

                    // Restore ThreadGroup tree, lifecycle, and resource attributes.
                    apply_tg_attributes(&tables, tg, tg_snap)?;

                    let mut temp_leader_owner = if leader_is_member {
                        let leader_snap = task_by_tid[&tg_snap.tgid];
                        restore_task_fields(&tables, &mut spawned.owner, leader_snap)?;
                        restored_tasks.insert(tg_snap.tgid, (spawned.task, spawned.owner));
                        None
                    } else {
                        Some(spawned.owner)
                    };

                    for &tid in &tg_snap.member_tids {
                        if tid == tg_snap.tgid {
                            continue;
                        }
                        let task_snap = task_by_tid[&tid];
                        let handles = resolve_handles(tid, task_snap.resources);
                        let blocked =
                            SigSet(task_snap.private_state.blocked_mask).without_uncatchable();
                        tables.next_tid.store(tid, Ordering::Relaxed);
                        let mut child = tables.clone_thread(tg, blocked, thread, handles)?;
                        restore_task_fields(&tables, &mut child.owner, task_snap)?;
                        restored_tasks.insert(tid, (child.task, child.owner));
                    }

                    if let Some(temp_owner) = temp_leader_owner.take() {
                        // Leader thread had already exited while worker threads stayed alive.
                        let _ =
                            tables.exit_task_with_status(temp_owner, ExitStatus::Normal(0), thread);
                    }

                    // Queue task-directed and group-directed pending signals AFTER all
                    // member tasks and their blocked masks are restored.
                    for &tid in &tg_snap.member_tids {
                        let task_handle = restored_tasks[&tid].0;
                        for info in &task_by_tid[&tid].task_pending {
                            tables.queue_task_signal(
                                task_handle,
                                info.signo,
                                info.to_abi(),
                                thread,
                            )?;
                        }
                    }
                    for info in &tg_snap.group_pending {
                        tables.queue_group_signal(tg, info.signo, info.to_abi(), thread)?;
                    }

                    restored_tgs.insert(tg_snap.tgid, tg);
                }

                ThreadGroupLifecycleSnapshot::Zombie { wait_status } => {
                    // Spawn temporarily with `exit_signal = 0` so transitioning to Zombie
                    // does NOT deliver a spurious `SIGCHLD` to the parent.
                    tables.next_tid.store(tg_snap.tgid, Ordering::Relaxed);
                    let spawned = tables.spawn_process_inner(
                        parent_tg,
                        sh,
                        0,
                        thread,
                        TaskHandleSet::default(),
                        SigSet::EMPTY,
                    )?;
                    let tg = spawned.thread_group;
                    apply_tg_attributes(&tables, tg, tg_snap)?;

                    let _ = tables.exit_task_with_status(
                        spawned.owner,
                        ExitStatus::RawWstatus(wait_status),
                        thread,
                    );

                    // Restore configured `exit_signal` on the zombie for `wait4` filtering.
                    {
                        let mut pt_guard = tables.process_tree_lock.write();
                        if let Some(lc) =
                            tables
                                .tg_lifecycle
                                .write_with(&mut pt_guard, &tables.thread_groups, tg)
                        {
                            lc.exit_signal = tg_snap.exit_signal;
                        }
                    }

                    // Zombies never deliver signals; `validate()` already rejects
                    // non-empty zombie `group_pending`.
                    debug_assert!(tg_snap.group_pending.is_empty());

                    restored_tgs.insert(tg_snap.tgid, tg);
                }
            }
        }

        // Release any unreferenced `SignalHandlers` rows so zero slots leak.
        for (&sighand_id, &count) in &sighand_assigned {
            if count == 0 {
                tables.release_signal_handlers_direct(sighand_handles[&sighand_id], thread);
            }
        }

        tables.next_tid.store(snapshot.next_tid, Ordering::Release);
        tables.rebuild_pid_index(thread);

        debug_assert_eq!(held_lock_count(), 0);
        Ok(RestoredTaskTree {
            tables,
            thread_groups: restored_tgs,
            tasks: restored_tasks,
        })
    }
}

fn apply_tg_attributes(
    tables: &TaskTables,
    tg: Handle<ThreadGroup>,
    snap: &ThreadGroupSnapshot,
) -> Result<(), TaskTreeSnapshotError> {
    {
        let mut pt_guard = tables.process_tree_lock.write();
        let links = tables
            .tg_tree
            .write_with(&mut pt_guard, &tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        links.pgid = snap.pgid;
        links.sid = snap.sid;
        let lc = tables
            .tg_lifecycle
            .write_with(&mut pt_guard, &tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        lc.wait_event_flags = snap.wait_event_flags;
        lc.is_child_subreaper = u32::from(snap.is_child_subreaper);
    }
    {
        let mut tg_guard = tables
            .tg_signal_lock
            .write(&tables.thread_groups, tg)
            .ok_or(TaskTreeSnapshotError::Host(HostError::NotFound))?;
        let res = tg_guard.write(&tables.tg_resources);
        res.limits = snap.limits;
        res.dumpable = snap.dumpable;
    }
    Ok(())
}

fn restore_task_fields(
    tables: &TaskTables,
    owner: &mut PrivateOwner<Task>,
    snap: &TaskSnapshot,
) -> Result<(), TaskTreeSnapshotError> {
    let task = owner.handle();
    tables.set_comm(task, &snap.comm);
    tables.set_pdeathsig(task, snap.pdeathsig)?;
    tables.set_cpu_affinity(task, snap.cpu_affinity)?;
    tables.set_task_credentials(owner, snap.credentials);
    tables.set_task_groups(owner, snap.groups.clone());
    *tables.general_regs_mut(owner) = snap.general_regs;
    *tables.fp_state_mut(owner) = snap.fp_state;
    tables.set_fp_ext_state(owner, snap.fp_ext.clone());
    *tables.restart_record_mut(owner) = snap.restart;
    {
        let st = tables.private_state_mut(owner);
        *st = snap.private_state;
        st.deferred = DeferredList::new();
    }
    tables.set_blocked_mask(owner, SigSet(snap.private_state.blocked_mask));
    if let Some(a) = tables.task_atomics.get_guarded(&tables.tasks, task) {
        a.robust_list_head
            .store(snap.private_state.robust_list_head, Ordering::Release);
        a.robust_list_len
            .store(snap.private_state.robust_list_len, Ordering::Release);
        a.ptrace_resume_sig
            .store(snap.ptrace_resume_sig, Ordering::Release);
    }
    Ok(())
}
