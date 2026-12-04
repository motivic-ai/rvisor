use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SI_KERNEL, SIGCONT, SIGHUP, SigInfo};
use rvisor_kernel_core::kind::{FsContext, Task, ThreadGroup};
use rvisor_kernel_table::{Handle, PrivateOwner, ReadLockToken, RegisteredThread};

use crate::signal::is_valid_signal;
use crate::tables::{GROUP_STOPPED, TaskTables};

use super::{PROC_STATE_ALIVE, PROC_STATE_ZOMBIE};

impl TaskTables {
    // =========================================================================
    // PID/TID Lookups, Process Groups, Subreaper, and tkill / tgkill / kill
    // =========================================================================

    /// Look up a live `Task` handle by its `tid`.
    pub fn find_task_by_tid(&self, tid: u32) -> Option<Handle<Task>> {
        let h = self.pid_index.read().unwrap().tids.get(&tid).copied()?;
        self.tasks.is_live(h).then_some(h)
    }

    /// Look up a live `ThreadGroup` handle by its `pid` (`tgid`).
    pub fn find_thread_group_by_pid(&self, pid: u32) -> Option<Handle<ThreadGroup>> {
        let h = self.pid_index.read().unwrap().tgids.get(&pid).copied()?;
        self.thread_groups.is_live(h).then_some(h)
    }

    /// Rebuild the runtime `tid`/`tgid` lookup index from live table rows
    /// (called on snapshot restore).
    pub fn rebuild_pid_index(&self, thread: &RegisteredThread) {
        let mut new_tids = std::collections::HashMap::new();
        let mut new_tgids = std::collections::HashMap::new();
        let pin = thread.pin();
        self.tasks.for_each_live(|h| {
            if let Some(m) = self.task_meta.get(&pin, &self.tasks, h) {
                new_tids.insert(m.tid, h);
            }
        });
        self.thread_groups.for_each_live(|h| {
            if let Some(m) = self.tg_meta.get(&pin, &self.thread_groups, h) {
                new_tgids.insert(m.tgid, h);
            }
        });
        let mut idx = self.pid_index.write().unwrap();
        idx.tids = new_tids;
        idx.tgids = new_tgids;
    }

    /// Linux `tgkill(tgid, tid, sig)`: send a thread-directed signal to `tid`,
    /// verifying that `tid` belongs to thread group `tgid`.
    ///
    /// - `signo == 0`: validates target existence and returns `Ok(false)`.
    /// - Returns `Err(Errno::ESRCH)` if `tid` does not exist or its `tgid != tgid`.
    pub fn tgkill(
        &self,
        tgid: u32,
        tid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let task = self.find_task_by_tid(tid).ok_or(Errno::ESRCH)?;
        let meta = self.task_meta(thread, task).ok_or(Errno::ESRCH)?;
        if meta.tgid != tgid {
            return Err(Errno::ESRCH);
        }
        if signo == 0 {
            return Ok(false);
        }
        self.queue_task_signal(task, signo, info, thread)
    }

    /// Linux `tkill(tid, sig)`: send a thread-directed signal to `tid`.
    ///
    /// - `signo == 0`: validates target existence and returns `Ok(false)`.
    pub fn tkill(
        &self,
        tid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let task = self.find_task_by_tid(tid).ok_or(Errno::ESRCH)?;
        if signo == 0 {
            return Ok(false);
        }
        self.queue_task_signal(task, signo, info, thread)
    }

    /// Send a process-directed signal to process `pid` (`kill(pid, sig)` for `pid > 0`).
    pub fn kill_process(
        &self,
        pid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<bool, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let tg = self.find_thread_group_by_pid(pid).ok_or(Errno::ESRCH)?;
        if signo == 0 {
            return Ok(false);
        }
        self.queue_group_signal(tg, signo, info, thread)
    }

    /// Send a process-directed signal to every alive process in process group `pgid`.
    ///
    /// Returns the number of matching target processes, or `Err(Errno::ESRCH)`
    /// if no process belongs to `pgid`.
    pub fn kill_process_group(
        &self,
        pgid: u32,
        signo: i32,
        info: SigInfo,
        thread: &RegisteredThread,
    ) -> Result<usize, Errno> {
        if signo != 0 && !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        let mut targets = Vec::new();
        {
            let pt_guard = self.process_tree_lock.read();
            self.thread_groups.for_each_live(|tg| {
                if let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                    && links.pgid == pgid
                    && self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, tg)
                        .is_some_and(|lc| lc.state == PROC_STATE_ALIVE)
                {
                    targets.push(tg);
                }
            });
        }
        if targets.is_empty() {
            return Err(Errno::ESRCH);
        }
        if signo != 0 {
            for &tg in &targets {
                let _ = self.queue_group_signal(tg, signo, info, thread);
            }
        }
        Ok(targets.len())
    }

    /// Return the parent PID (`ppid`) of `tg`, or `0` if `tg` has no parent (init).
    pub fn thread_group_ppid(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Option<u32> {
        let parent = {
            let pt_guard = self.process_tree_lock.read();
            self.tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)?
                .parent
        };
        if !parent.is_valid() {
            return Some(0);
        }
        Some(self.thread_group_meta(thread, parent).map_or(0, |m| m.tgid))
    }

    /// Return `(pgid, sid)` of `tg` under `LockLevel::ProcessTree`.
    pub fn thread_group_pgid_sid(&self, tg: Handle<ThreadGroup>) -> Option<(u32, u32)> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        Some((links.pgid, links.sid))
    }

    pub(super) fn is_alive_locked(
        &self,
        guard: &impl ReadLockToken,
        tg: Handle<ThreadGroup>,
    ) -> bool {
        self.tg_lifecycle
            .read_with(guard, &self.thread_groups, tg)
            .is_some_and(|lc| lc.state == PROC_STATE_ALIVE)
    }

    /// Session of process group `pgid`, or `None` when it has no live member.
    pub fn process_group_session(&self, pgid: u32) -> Option<u32> {
        let pt_guard = self.process_tree_lock.read();
        let mut sid = None;
        self.thread_groups.for_each_live(|tg| {
            if sid.is_none()
                && let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(&pt_guard, tg)
            {
                sid = Some(links.sid);
            }
        });
        sid
    }

    /// POSIX orphaned process group: no live member of `pgid` has a live parent in
    /// another process group of the same session.
    pub fn is_orphaned_process_group(&self, pgid: u32) -> bool {
        let pt_guard = self.process_tree_lock.read();
        self.is_orphaned_pgrp_locked(&pt_guard, pgid)
    }

    pub(super) fn is_orphaned_pgrp_locked(&self, guard: &impl ReadLockToken, pgid: u32) -> bool {
        let mut orphaned = true;
        self.thread_groups.for_each_live(|tg| {
            if orphaned
                && let Some(links) = self.tg_tree.read_with(guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(guard, tg)
                && links.parent.is_valid()
                && self.is_alive_locked(guard, links.parent)
                && let Some(parent) =
                    self.tg_tree
                        .read_with(guard, &self.thread_groups, links.parent)
                && parent.sid == links.sid
                && parent.pgid != pgid
            {
                orphaned = false;
            }
        });
        orphaned
    }

    /// Returns `true` if any live process in `pgid` is currently in a job-control stop.
    ///
    /// Lock order: called under `LockLevel::ProcessTree` (70), briefly acquires
    /// `LockLevel::ThreadGroupSignal` (80) one thread group at a time.
    pub(super) fn pgrp_has_stopped_member_locked(
        &self,
        guard: &impl ReadLockToken,
        pgid: u32,
    ) -> bool {
        let mut has_stopped = false;
        self.thread_groups.for_each_live(|tg| {
            if !has_stopped
                && let Some(links) = self.tg_tree.read_with(guard, &self.thread_groups, tg)
                && links.pgid == pgid
                && self.is_alive_locked(guard, tg)
                && self
                    .tg_signal_lock
                    .read(&self.thread_groups, tg)
                    .is_some_and(|g| g.read(&self.tg_sig_state).stopped & GROUP_STOPPED != 0)
            {
                has_stopped = true;
            }
        });
        has_stopped
    }

    /// Deliver `SIGHUP` followed by `SIGCONT` to every live process in a newly
    /// orphaned process group containing stopped members (POSIX / Linux
    /// `kill_orphaned_pgrp`). Must be called with zero kernel locks held.
    pub(super) fn kill_orphaned_pgrp(&self, pgid: u32, thread: &RegisteredThread) {
        let info = SigInfo {
            code: SI_KERNEL,
            ..SigInfo::default()
        };
        let _ = self.kill_process_group(pgid, SIGHUP, info, thread);
        let _ = self.kill_process_group(pgid, SIGCONT, info, thread);
    }

    /// Collect the distinct valid [`FsContext`] handles of all live tasks belonging
    /// to session `sid` (used by `session_clear_tty`).
    pub fn session_fs_contexts(
        &self,
        sid: u32,
        thread: &RegisteredThread,
    ) -> Vec<Handle<FsContext>> {
        if sid == 0 {
            return Vec::new();
        }
        let tgs: Vec<Handle<ThreadGroup>> = {
            let pt_guard = self.process_tree_lock.read();
            let mut out = Vec::new();
            self.thread_groups.for_each_live(|tg| {
                if let Some(links) = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)
                    && links.sid == sid
                    && self.is_alive_locked(&pt_guard, tg)
                {
                    out.push(tg);
                }
            });
            out
        };
        let mut contexts = Vec::new();
        for tg in tgs {
            if let Some(tasks) = self.thread_group_tasks(tg) {
                for task in tasks {
                    if let Some(h) = self.task_handles(thread, task)
                        && h.fs_context.is_valid()
                        && !contexts.contains(&h.fs_context)
                    {
                        contexts.push(h.fs_context);
                    }
                }
            }
        }
        contexts
    }

    /// Update `tg`'s process group ID (`setpgid`). Pass `pgid == 0` to set
    /// `pgid = tg.tgid`.
    pub fn set_pgid(&self, tg: Handle<ThreadGroup>, pgid: u32) -> Result<u32, Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let tgid = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?
            .tgid;
        let new_pgid = if pgid == 0 { tgid } else { pgid };
        let links = self
            .tg_tree
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        links.pgid = new_pgid;
        Ok(new_pgid)
    }

    /// Like [`Self::set_pgid`], and also checks whether moving `tg` newly orphaned
    /// either its old or new process group while it had stopped members (POSIX /
    /// Linux `kill_orphaned_pgrp`), sending `SIGHUP` + `SIGCONT` if so.
    ///
    /// Returns `(new_pgid, orphaned_pgrp_signaled)`.
    pub fn set_pgid_with_orphan_check(
        &self,
        tg: Handle<ThreadGroup>,
        pgid: u32,
        thread: &RegisteredThread,
    ) -> Result<(u32, bool), Errno> {
        let (new_pgid, orphaned_to_kill) = {
            let mut pt_guard = self.process_tree_lock.write();
            let tgid = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?
                .tgid;
            let new_pgid = if pgid == 0 { tgid } else { pgid };
            let old_pgid = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?
                .pgid;

            let mut candidates: Vec<u32> = Vec::new();
            if old_pgid != new_pgid {
                for &cand in &[old_pgid, new_pgid] {
                    if cand != 0
                        && !candidates.contains(&cand)
                        && !self.is_orphaned_pgrp_locked(&pt_guard, cand)
                    {
                        candidates.push(cand);
                    }
                }
            }

            let links = self
                .tg_tree
                .write_with(&mut pt_guard, &self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            links.pgid = new_pgid;

            let mut to_kill = Vec::new();
            for cand in candidates {
                if self.is_orphaned_pgrp_locked(&pt_guard, cand)
                    && self.pgrp_has_stopped_member_locked(&pt_guard, cand)
                {
                    to_kill.push(cand);
                }
            }
            (new_pgid, to_kill)
        };

        let signaled = !orphaned_to_kill.is_empty();
        for cand in orphaned_to_kill {
            self.kill_orphaned_pgrp(cand, thread);
        }
        Ok((new_pgid, signaled))
    }

    /// Create a new session (`setsid`): sets both `sid` and `pgid` to `tg.tgid`.
    ///
    /// Returns `Err(Errno::EPERM)` if any process group (not only `tg`'s own)
    /// already has `pgid == tg.tgid`, as Linux does.
    pub fn set_sid(&self, tg: Handle<ThreadGroup>) -> Result<u32, Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let tgid = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?
            .tgid;
        let mut group_exists = false;
        self.thread_groups.for_each_live(|other| {
            group_exists |= self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, other)
                .is_some_and(|l| l.pgid == tgid);
        });
        if group_exists {
            return Err(Errno::EPERM);
        }
        let links = self
            .tg_tree
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        links.pgid = tgid;
        links.sid = tgid;
        Ok(tgid)
    }

    /// Enable or disable `PR_SET_CHILD_SUBREAPER` on `tg`.
    pub fn set_child_subreaper(&self, tg: Handle<ThreadGroup>, enabled: bool) -> Result<(), Errno> {
        let mut pt_guard = self.process_tree_lock.write();
        let lc = self
            .tg_lifecycle
            .write_with(&mut pt_guard, &self.thread_groups, tg)
            .ok_or(Errno::ESRCH)?;
        lc.is_child_subreaper = u32::from(enabled);
        Ok(())
    }

    /// Query `PR_GET_CHILD_SUBREAPER` on `tg`.
    pub fn is_child_subreaper(&self, tg: Handle<ThreadGroup>) -> Option<bool> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.is_child_subreaper != 0)
    }

    /// Returns `true` if `tg` has transitioned to `PROC_STATE_ZOMBIE`.
    pub fn thread_group_is_zombie(&self, tg: Handle<ThreadGroup>) -> Option<bool> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.state == PROC_STATE_ZOMBIE)
    }

    /// Return the encoded Linux `wstatus` stored on `tg`.
    pub fn thread_group_wait_status(&self, tg: Handle<ThreadGroup>) -> Option<i32> {
        let pt_guard = self.process_tree_lock.read();
        let lc = self
            .tg_lifecycle
            .read_with(&pt_guard, &self.thread_groups, tg)?;
        Some(lc.wait_status)
    }

    /// Snapshot the list of child `ThreadGroup` handles of `tg`.
    pub fn thread_group_children(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<Vec<Handle<ThreadGroup>>> {
        let pt_guard = self.process_tree_lock.read();
        let links = self.tg_tree.read_with(&pt_guard, &self.thread_groups, tg)?;
        let mut out = Vec::with_capacity(links.children.len() as usize);
        let mut cur = links.children.head;
        while cur.is_valid() {
            out.push(cur);
            cur = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, cur)
                .map_or(Handle::INVALID, |l| l.sibling_links.next);
        }
        Some(out)
    }

    /// Snapshot the list of live `Task` handles currently belonging to `tg`.
    pub fn thread_group_tasks(&self, tg: Handle<ThreadGroup>) -> Option<Vec<Handle<Task>>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        let head = *tg_guard.read(&self.tg_tasks);
        let mut out = Vec::with_capacity(head.len() as usize);
        let mut cur = head.head;
        while cur.is_valid() {
            out.push(cur);
            cur = self
                .task_tg_links
                .try_read(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
        }
        Some(out)
    }

    /// Return the sandbox's `init` (`pid 1`) `ThreadGroup` handle (`Handle::INVALID`
    /// if not yet spawned).
    #[inline]
    pub fn init_thread_group(&self) -> Handle<ThreadGroup> {
        self.init_tg.load(Ordering::Acquire)
    }

    // --- Per-task TLS / clear_child_tid / set_child_tid / robust_list helpers ---

    /// Read a task's `clear_child_tid` pointer.
    #[inline]
    pub fn clear_child_tid(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.private_state(owner).clear_child_tid
    }

    /// Update a task's `clear_child_tid` pointer (`set_tid_address(2)`).
    #[inline]
    pub fn set_clear_child_tid(&self, owner: &mut PrivateOwner<Task>, uaddr: u64) {
        self.private_state_mut(owner).clear_child_tid = uaddr;
    }

    /// Read a task's `set_child_tid` pointer.
    #[inline]
    pub fn set_child_tid(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.private_state(owner).set_child_tid
    }

    /// Read a task's TLS pointer (`tpidr_el0`).
    #[inline]
    pub fn tls(&self, owner: &PrivateOwner<Task>) -> u64 {
        self.general_regs(owner).tpidr_el0
    }

    /// Update a task's TLS pointer (`tpidr_el0`).
    #[inline]
    pub fn set_tls(&self, owner: &mut PrivateOwner<Task>, tls: u64) {
        self.general_regs_mut(owner).tpidr_el0 = tls;
    }

    /// Register a task's robust futex list (`set_robust_list(2)`), validating
    /// `len == ROBUST_LIST_HEAD_SIZE` (24 bytes on 64-bit Linux).
    #[inline]
    pub fn set_robust_list(
        &self,
        owner: &mut PrivateOwner<Task>,
        head: u64,
        len: u64,
    ) -> Result<(), Errno> {
        if len != crate::futex::ROBUST_LIST_HEAD_SIZE {
            return Err(Errno::EINVAL);
        }
        let task = owner.handle();
        let st = self.private_state_mut(owner);
        st.robust_list_head = head;
        st.robust_list_len = len;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.robust_list_head.store(head, Ordering::Release);
            a.robust_list_len.store(len, Ordering::Release);
        }
        Ok(())
    }

    /// Clear a task's robust futex list (e.g. on `execve`).
    #[inline]
    pub fn clear_robust_list(&self, owner: &mut PrivateOwner<Task>) {
        let task = owner.handle();
        let st = self.private_state_mut(owner);
        st.robust_list_head = 0;
        st.robust_list_len = 0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, task) {
            a.robust_list_head.store(0, Ordering::Release);
            a.robust_list_len.store(0, Ordering::Release);
        }
    }

    /// Read a task's registered `(robust_list_head, robust_list_len)` (`get_robust_list(2)`).
    #[inline]
    pub fn get_robust_list(&self, owner: &PrivateOwner<Task>) -> (u64, u64) {
        let st = self.private_state(owner);
        (st.robust_list_head, st.robust_list_len)
    }

    /// Read any live task's registered `(robust_list_head, robust_list_len)` lock-free.
    #[inline]
    pub fn get_robust_list_for_task(&self, task: Handle<Task>) -> Option<(u64, u64)> {
        let a = self.task_atomics.get_guarded(&self.tasks, task)?;
        let len = a.robust_list_len.load(Ordering::Acquire);
        let head = a.robust_list_head.load(Ordering::Acquire);
        Some((head, len))
    }
}
