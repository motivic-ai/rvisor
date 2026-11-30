//! Process state a snapshot of a single-task sandbox carries next to the task's
//! registers, [`RestartRecord`](crate::RestartRecord) and
//! [`TaskPrivateState`](crate::TaskPrivateState) (which hold `clear_child_tid`,
//! the robust list, `sigaltstack` and the blocked and saved masks).
//!
//! An explicit record rather than `RVTB0001` table images: restoring the task
//! tables as images needs a `TaskTables` built from restored tables, rewritten
//! handles into the mm tables and rebuilt runtime state (pid index, waiters,
//! futexes), which is the multi-process work. Refused instead of carried: child
//! processes, a changed process group or session, job-control stop, an exiting
//! or killed process, and more than one thread.

use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGKILL, SigSet};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, PrivateOwner, RegisteredThread, RowWriteGuard};

use crate::futex::FUTEX_TID_MASK;
use crate::resources::{NR_OPEN_MAX, RLIM_NLIMITS, RLIMIT_NOFILE, RLimit, TASK_COMM_LEN};
use crate::signal::{PendingSignalQueue, PlainSigAction, QueuedSigInfo};
use crate::tables::TaskTables;

/// Signal dispositions, pending signals, resource limits and identity of the
/// sandbox's only process.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ProcessSnapshotState {
    /// Dispositions that differ from the default, as `(signo, action)`.
    pub actions: Vec<(i32, PlainSigAction)>,
    /// Thread-directed pending signals in queue order.
    pub task_pending: Vec<QueuedSigInfo>,
    /// Process-directed pending signals in queue order.
    pub group_pending: Vec<QueuedSigInfo>,
    pub limits: [RLimit; RLIM_NLIMITS],
    pub dumpable: u32,
    pub comm: [u8; TASK_COMM_LEN],
    pub pdeathsig: i32,
    pub child_subreaper: bool,
    /// Next thread id the sandbox hands out.
    pub next_tid: u32,
}

impl TaskTables {
    /// Capture `task`'s process state with the world stopped. `Err` names state
    /// the record cannot describe, so the snapshot must be refused.
    pub fn capture_process_snapshot_state(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Result<ProcessSnapshotState, &'static str> {
        const GONE: &str = "task exited during capture";
        let meta = self.task_meta(thread, task).ok_or(GONE)?;
        let tg = meta.thread_group;
        if meta.tid != meta.tgid || tg != self.init_thread_group() {
            return Err("the only task left is not the initial thread of the initial process");
        }
        let child_subreaper = {
            let pt = self.process_tree_lock.read();
            let links = self
                .tg_tree
                .read_with(&pt, &self.thread_groups, tg)
                .ok_or(GONE)?;
            if links.children.len != 0 {
                return Err("the process has child processes it has not reaped");
            }
            if (links.pgid, links.sid) != (meta.tgid, meta.tgid) {
                return Err("the process left its initial process group or session");
            }
            self.tg_lifecycle
                .read_with(&pt, &self.thread_groups, tg)
                .ok_or(GONE)?
                .is_child_subreaper
                != 0
        };

        let tg_guard = self
            .tg_signal_lock
            .write(&self.thread_groups, tg)
            .ok_or(GONE)?;
        let sig = *tg_guard.read(&self.tg_sig_state);
        if sig.exiting != 0 {
            return Err("the process is exiting");
        }
        if sig.stopped != 0 {
            return Err("the process is stopped by a job-control signal");
        }
        if tg_guard.read(&self.tg_tasks).len != 1 {
            return Err("the process has threads that have not finished exiting");
        }
        let task_queue = *self
            .task_pending
            .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, task)
            .map_err(|_| GONE)?;
        if (task_queue.pending_mask().0 | sig.pending.pending_mask().0) & SigSet::of(SIGKILL).0 != 0
        {
            return Err("the process is being killed");
        }
        let resources = *tg_guard.read(&self.tg_resources);
        let actions = {
            let sh_guard = self
                .sh_lock
                .read(&self.signal_handlers, sig.signal_handlers)
                .ok_or(GONE)?;
            let default = PlainSigAction::default_action();
            sh_guard
                .read(&self.sh_actions)
                .actions
                .iter()
                .enumerate()
                .filter(|&(_, act)| *act != default)
                .map(|(idx, act)| (idx as i32 + 1, *act))
                .collect()
        };

        Ok(ProcessSnapshotState {
            actions,
            task_pending: self.pending_infos_locked(&tg_guard, &task_queue, thread),
            group_pending: self.pending_infos_locked(&tg_guard, &sig.pending, thread),
            limits: resources.limits,
            dumpable: resources.dumpable,
            comm: self.comm(task),
            pdeathsig: self.pdeathsig(task),
            child_subreaper,
            next_tid: self.next_tid.load(Ordering::Relaxed),
        })
    }

    fn pending_infos_locked(
        &self,
        tg_guard: &RowWriteGuard<'_, ThreadGroup>,
        queue: &PendingSignalQueue,
        thread: &RegisteredThread,
    ) -> Vec<QueuedSigInfo> {
        let mut out = Vec::new();
        let pin = thread.pin();
        let mut cur = queue.items.head;
        while cur.is_valid() {
            if let Some(info) = self.si_info.get(&pin, &self.signal_items, cur) {
                out.push(*info);
            }
            cur = self
                .si_links
                .try_read_from_write(tg_guard, &self.si_owner, &self.signal_items, cur)
                .map_or(Handle::INVALID, |l| l.next);
        }
        let bare = queue.pending_std & !u64::from(queue.std_info_mask);
        for signo in 1..=31 {
            if bare & SigSet::of(signo).0 != 0 {
                out.push(QueuedSigInfo {
                    signo,
                    ..QueuedSigInfo::default()
                });
            }
        }
        out
    }

    /// Install `state` on the freshly spawned initial task `owner`. The task's
    /// blocked mask must already be restored, so that blocked signals stay pending.
    pub fn restore_process_snapshot_state(
        &self,
        owner: &PrivateOwner<Task>,
        thread: &RegisteredThread,
        state: &ProcessSnapshotState,
    ) -> Result<(), Errno> {
        let limits_ok = state.limits.iter().all(|l| l.cur <= l.max)
            && state.limits[RLIMIT_NOFILE as usize].max <= NR_OPEN_MAX;
        if !limits_ok || state.dumpable > 2 || state.next_tid > FUTEX_TID_MASK {
            return Err(Errno::EINVAL);
        }
        let task = owner.handle();
        let tg = self
            .task_meta(thread, task)
            .ok_or(Errno::ESRCH)?
            .thread_group;
        for &(signo, action) in &state.actions {
            self.sigaction(tg, signo, Some(action.to_abi()), thread)?;
        }
        {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            let resources = tg_guard.write(&self.tg_resources);
            resources.limits = state.limits;
            resources.dumpable = state.dumpable;
        }
        self.set_comm(task, &state.comm);
        self.set_pdeathsig(task, state.pdeathsig)?;
        self.set_child_subreaper(tg, state.child_subreaper)?;
        self.next_tid.fetch_max(state.next_tid, Ordering::Relaxed);
        for info in &state.task_pending {
            self.queue_task_signal(task, info.signo, info.to_abi(), thread)?;
        }
        for info in &state.group_pending {
            self.queue_group_signal(tg, info.signo, info.to_abi(), thread)?;
        }
        Ok(())
    }
}
