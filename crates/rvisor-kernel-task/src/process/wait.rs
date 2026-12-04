use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::SIGCHLD;
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{Task, ThreadGroup, WaitQueue};
use rvisor_kernel_table::{DeferredList, Handle, Plain, PrivateOwner, RegisteredThread};

use crate::cputime::CpuTimes;
use crate::signal::PendingSignalQueue;
use crate::tables::TaskTables;
use crate::wait::{WaitKind, WaitResult};
use crate::wait_queue::WakeKind;

use super::{
    PROC_STATE_REAPED, PROC_STATE_ZOMBIE, PtraceState, WAIT_EVENT_CONTINUED, WAIT_EVENT_STOPPED,
    WALL, WCLONE, WCONTINUED, WNOHANG, WNOTHREAD, WNOWAIT, WSKIP_EXITED, WSTATUS_CONTINUED,
    WUNTRACED, WaitChildError, WaitChildResult, wstatus_stopped,
};

/// Allowed option bits for [`TaskTables::wait_for_child`].
const WAIT4_VALID_OPTIONS: u32 =
    WNOHANG | WUNTRACED | WCONTINUED | WNOWAIT | WNOTHREAD | WALL | WCLONE | WSKIP_EXITED;

impl TaskTables {
    /// Ensure `tg` has a live `child_wait_queue` for `wait4`/`waitpid` blocking.
    fn ensure_child_wait_queue(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        {
            let pt_guard = self.process_tree_lock.read();
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                && lc.child_wait_queue.is_valid()
            {
                return Ok(lc.child_wait_queue);
            }
        }
        // Allocate outside ProcessTree lock.
        let fresh = self.wait_table.create_queue(thread)?;
        let installed = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                drop(pt_guard);
                let _ = self.wait_table.destroy_queue(fresh, thread);
                return Err(HostError::NotFound);
            };
            if lc.child_wait_queue.is_valid() {
                lc.child_wait_queue
            } else {
                lc.child_wait_queue = fresh;
                fresh
            }
        };
        if installed != fresh {
            let _ = self.wait_table.destroy_queue(fresh, thread);
        }
        Ok(installed)
    }

    /// Ensure `tg` has a live `group_exit_wait_queue` (for waiting on sibling
    /// threads to finish exiting during `exit_group` / `execve` de-thread).
    pub fn ensure_group_exit_wait_queue(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
    ) -> Result<Handle<WaitQueue>, HostError> {
        {
            let pt_guard = self.process_tree_lock.read();
            if let Some(lc) = self
                .tg_lifecycle
                .read_with(&pt_guard, &self.thread_groups, tg)
                && lc.group_exit_wait_queue.is_valid()
            {
                return Ok(lc.group_exit_wait_queue);
            }
        }
        let fresh = self.wait_table.create_queue(thread)?;
        let installed = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(lc) = self
                .tg_lifecycle
                .write_with(&mut pt_guard, &self.thread_groups, tg)
            else {
                drop(pt_guard);
                let _ = self.wait_table.destroy_queue(fresh, thread);
                return Err(HostError::NotFound);
            };
            if lc.group_exit_wait_queue.is_valid() {
                lc.group_exit_wait_queue
            } else {
                lc.group_exit_wait_queue = fresh;
                fresh
            }
        };
        if installed != fresh {
            let _ = self.wait_table.destroy_queue(fresh, thread);
        }
        Ok(installed)
    }

    /// Wait until the number of live tasks in the caller's thread group drops
    /// to at most `target_remaining` (e.g., `1` when waiting for all sibling
    /// threads to exit during `exit_group` or `execve` de-threading).
    pub fn wait_for_group_threads_exit(
        &self,
        owner: &PrivateOwner<Task>,
        target_remaining: u32,
        thread: &mut RegisteredThread,
    ) -> Result<WaitResult, HostError> {
        let task = owner.handle();
        let meta = self.task_meta(thread, task).ok_or(HostError::NotFound)?;
        let tg = meta.thread_group;
        if self
            .thread_group_live_tasks(tg)
            .is_none_or(|n| n <= target_remaining)
        {
            return Ok(WaitResult::Woken);
        }
        let wq = self.ensure_group_exit_wait_queue(tg, thread)?;
        self.wait_on_queue(owner, thread, wq, 0, 0, WaitKind::Short, None, || {
            self.thread_group_live_tasks(tg)
                .is_none_or(|n| n <= target_remaining)
        })
    }

    /// Linux `wait4` / `waitpid` (`wait_for_child`).
    ///
    /// # `pid` selector
    /// - `pid > 0`: specific child whose `pid == pid as u32`.
    /// - `pid == -1`: any child of the caller's thread group.
    /// - `pid == 0`: any child whose `pgid` equals the caller's `pgid`.
    /// - `pid < -1`: any child whose `pgid == pid.unsigned_abs()`.
    ///
    /// # `options`
    /// Supports [`WNOHANG`], [`WUNTRACED`]/[`WSTOPPED`](super::WSTOPPED), [`WCONTINUED`], and [`WNOWAIT`].
    ///
    /// # Return Value
    /// - `Ok(Some(WaitChildResult { pid, wstatus }))`: reaped a zombie child (or
    ///   reported a stopped/continued child).
    /// - `Ok(None)`: `WNOHANG` was set and matching child(ren) exist but none
    ///   currently have a reportable state change.
    /// - `Err(WaitChildError::Errno(Errno::ECHILD))`: no matching child exists.
    /// - `Err(WaitChildError::InterruptedBySignal)` / `InterruptedForStop`:
    ///   blocking wait interrupted cleanly via [`WaitKind::Interruptible`].
    pub fn wait_for_child(
        &self,
        owner: &PrivateOwner<Task>,
        pid: i32,
        options: u32,
        thread: &mut RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Option<WaitChildResult>, WaitChildError> {
        if (options & !WAIT4_VALID_OPTIONS) != 0 {
            return Err(WaitChildError::Errno(Errno::EINVAL));
        }

        let parent_task = owner.handle();
        let meta = self
            .task_meta(thread, parent_task)
            .ok_or(WaitChildError::Errno(Errno::ESRCH))?;
        let parent_tg = meta.thread_group;

        // Fast non-blocking path avoids allocating a child WaitQueue when a
        // child is already zombie / WNOHANG / ECHILD!
        if let Some(outcome) =
            self.try_wait_child_once(parent_tg, parent_task, pid, options, thread, deferred)?
        {
            return Ok(outcome);
        }

        // Blocking path: ensure child_wait_queue exists and attach this task.
        let wq = self
            .ensure_child_wait_queue(parent_tg, thread)
            .map_err(|_| WaitChildError::Errno(Errno::ENOMEM))?;
        let entry = self
            .wait_table
            .attach(wq, WakeKind::Task { task: parent_task }, 0, 0, thread)
            .map_err(|_| WaitChildError::Errno(Errno::ENOMEM))?;

        let outcome = loop {
            // Capture WaitTicket BEFORE scanning children under ProcessTree lock
            // so no child exit/stop/continue notification can be lost.
            let ticket = self.prepare_wait(parent_task);

            match self.try_wait_child_once(parent_tg, parent_task, pid, options, thread, deferred) {
                Ok(Some(found)) => break Ok(found),
                Ok(None) => {}
                Err(e) => break Err(e),
            }

            match self.wait_with_ticket(owner, thread, ticket, WaitKind::Interruptible, None) {
                WaitResult::Woken | WaitResult::TimedOut => continue,
                WaitResult::InterruptedBySignal => {
                    break Err(WaitChildError::InterruptedBySignal);
                }
                WaitResult::InterruptedByStop => {
                    break Err(WaitChildError::InterruptedForStop);
                }
            }
        };

        let _ = self.wait_table.detach(wq, entry, thread);
        outcome
    }

    /// Single non-blocking scan of `parent_tg`'s children under `LockLevel::ProcessTree`.
    ///
    /// Returns:
    /// - `Ok(Some(Some(res)))` -> matched & reaped/consumed a child event.
    /// - `Ok(Some(None))` -> `wnohang` was true and matching children exist (none ready).
    /// - `Ok(None)` -> `wnohang` is false and matching children exist (caller must block).
    /// - `Err(ECHILD)` -> no matching children exist.
    fn try_wait_child_once(
        &self,
        parent_tg: Handle<ThreadGroup>,
        caller: Handle<Task>,
        pid: i32,
        options: u32,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Option<Option<WaitChildResult>>, WaitChildError> {
        let wnohang = (options & WNOHANG) != 0;
        let wuntraced = (options & WUNTRACED) != 0;
        let wcontinued = (options & WCONTINUED) != 0;
        let wnowait = (options & WNOWAIT) != 0;
        enum FoundChild {
            ReapZombie {
                child_tg: Handle<ThreadGroup>,
                child_pid: u32,
                wstatus: i32,
            },
            EventOnly(WaitChildResult),
            NoHang,
            NeedBlock,
            NoMatchingChildren,
        }

        let mut items_to_free = Vec::new();
        let mut old_sh = Handle::INVALID;
        let mut child_wqs_to_destroy = (Handle::INVALID, Handle::INVALID);

        let found = {
            let mut pt_guard = self.process_tree_lock.write();
            let Some(parent_links) = self
                .tg_tree
                .read_with(&pt_guard, &self.thread_groups, parent_tg)
                .copied()
            else {
                return Err(WaitChildError::Errno(Errno::ESRCH));
            };
            let parent_pgid = parent_links.pgid;

            let mut any_matching = false;
            let mut result = FoundChild::NoMatchingChildren;

            let mut cur = parent_links.children.head;
            while cur.is_valid() {
                let Some(child_links) = self
                    .tg_tree
                    .read_with(&pt_guard, &self.thread_groups, cur)
                    .copied()
                else {
                    break;
                };
                let next = child_links.sibling_links.next;
                let Some(child_lc) = self
                    .tg_lifecycle
                    .read_with(&pt_guard, &self.thread_groups, cur)
                    .copied()
                else {
                    cur = next;
                    continue;
                };

                let matches = if pid > 0 {
                    child_lc.tgid == pid as u32
                } else if pid == -1 {
                    true
                } else if pid == 0 {
                    child_links.pgid == parent_pgid
                } else {
                    child_links.pgid == pid.unsigned_abs()
                };

                // Linux `eligible_child`: a "clone" child (exit signal not `SIGCHLD`)
                // only for `__WCLONE`, the others only without it; both for `__WALL`
                // or when traced by the caller (`p->ptrace`).
                let ptrace_st = self.ptrace_state(cur);
                let traced_by_me = ptrace_st.is_some_and(|st| st.tracer == parent_tg);
                let clone_child = child_lc.exit_signal != SIGCHLD;
                let matches = matches
                    && (traced_by_me
                        || options & WALL != 0
                        || clone_child == (options & WCLONE != 0))
                    && (options & WNOTHREAD == 0
                        || child_lc.parent_task == caller
                        || !child_lc.parent_task.is_valid()
                        || self.task_meta(thread, child_lc.parent_task).is_none());
                // A zombie is no candidate unless exits are waited for (Linux
                // `wait_task_zombie` without `WEXITED`), so it alone gives `ECHILD`.
                let exited = child_lc.state == PROC_STATE_ZOMBIE;
                if !matches || (exited && options & WSKIP_EXITED != 0) {
                    cur = next;
                    continue;
                }
                any_matching = true;

                // 1. Check zombie first.
                if exited {
                    if wnowait {
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: child_lc.tgid,
                            wstatus: child_lc.wait_status,
                            cpu: CpuTimes::default(),
                        });
                    } else {
                        // Mark reaped, unlink from parent, drain group signals under ProcessTree -> ThreadGroupSignal.
                        if let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                        {
                            lc_mut.state = PROC_STATE_REAPED;
                            child_wqs_to_destroy =
                                (lc_mut.child_wait_queue, lc_mut.group_exit_wait_queue);
                            lc_mut.child_wait_queue = Handle::INVALID;
                            lc_mut.group_exit_wait_queue = Handle::INVALID;
                        }
                        self.unlink_child_locked(&mut pt_guard, parent_tg, cur);

                        if let Some(mut tg_guard) =
                            self.tg_signal_lock.write(&self.thread_groups, cur)
                        {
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
                            old_sh = st.signal_handlers;
                            st.signal_handlers = Handle::INVALID;
                        }

                        result = FoundChild::ReapZombie {
                            child_tg: cur,
                            child_pid: child_lc.tgid,
                            wstatus: child_lc.wait_status,
                        };
                    }
                    break;
                }

                // 2. Check job-control / ptrace stopped (implicit for tracees even without WUNTRACED).
                if (wuntraced || traced_by_me)
                    && (child_lc.wait_event_flags & WAIT_EVENT_STOPPED) != 0
                {
                    if !wnowait
                        && let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                    {
                        lc_mut.wait_event_flags &= !WAIT_EVENT_STOPPED;
                    }
                    let ev = ptrace_st.map_or(0, |st| st.stop_event);
                    let wstatus = wstatus_stopped(child_lc.stop_signal) | ((ev as i32) << 16);
                    result = FoundChild::EventOnly(WaitChildResult {
                        pid: child_lc.tgid,
                        wstatus,
                        cpu: CpuTimes::default(),
                    });
                    break;
                }

                // 3. Check job-control continued (WCONTINUED).
                if wcontinued && (child_lc.wait_event_flags & WAIT_EVENT_CONTINUED) != 0 {
                    if !wnowait
                        && let Some(lc_mut) =
                            self.tg_lifecycle
                                .write_with(&mut pt_guard, &self.thread_groups, cur)
                    {
                        lc_mut.wait_event_flags &= !WAIT_EVENT_CONTINUED;
                    }
                    result = FoundChild::EventOnly(WaitChildResult {
                        pid: child_lc.tgid,
                        wstatus: WSTATUS_CONTINUED,
                        cpu: CpuTimes::default(),
                    });
                    break;
                }

                cur = next;
            }

            // Also scan non-child tracees attached via `PTRACE_ATTACH` / `PTRACE_SEIZE`.
            if matches!(result, FoundChild::NoMatchingChildren) {
                let extra_tracees: Vec<(Handle<ThreadGroup>, PtraceState)> = self
                    .ptrace
                    .read()
                    .unwrap()
                    .iter()
                    .filter(|(_, st)| st.tracer == parent_tg)
                    .map(|(&tg, &st)| (tg, st))
                    .collect();
                for (tracee_tg, ptrace_st) in extra_tracees {
                    let Some(t_links) = self
                        .tg_tree
                        .read_with(&pt_guard, &self.thread_groups, tracee_tg)
                        .copied()
                    else {
                        continue;
                    };
                    if t_links.parent == parent_tg {
                        continue; // Already scanned above.
                    }
                    let Some(t_lc) = self
                        .tg_lifecycle
                        .read_with(&pt_guard, &self.thread_groups, tracee_tg)
                        .copied()
                    else {
                        continue;
                    };
                    let matches = if pid > 0 {
                        t_lc.tgid == pid as u32
                    } else if pid == -1 {
                        true
                    } else if pid == 0 {
                        t_links.pgid == parent_pgid
                    } else {
                        t_links.pgid == pid.unsigned_abs()
                    };
                    if !matches || t_lc.state == PROC_STATE_REAPED {
                        continue;
                    }
                    any_matching = true;
                    if (t_lc.wait_event_flags & WAIT_EVENT_STOPPED) != 0 {
                        if !wnowait
                            && let Some(lc_mut) = self.tg_lifecycle.write_with(
                                &mut pt_guard,
                                &self.thread_groups,
                                tracee_tg,
                            )
                        {
                            lc_mut.wait_event_flags &= !WAIT_EVENT_STOPPED;
                        }
                        let wstatus = wstatus_stopped(t_lc.stop_signal)
                            | ((ptrace_st.stop_event as i32) << 16);
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: t_lc.tgid,
                            wstatus,
                            cpu: CpuTimes::default(),
                        });
                        break;
                    }
                    if t_lc.state == PROC_STATE_ZOMBIE && options & WSKIP_EXITED == 0 {
                        if !wnowait {
                            self.ptrace.write().unwrap().remove(&tracee_tg);
                        }
                        result = FoundChild::EventOnly(WaitChildResult {
                            pid: t_lc.tgid,
                            wstatus: t_lc.wait_status,
                            cpu: CpuTimes::default(),
                        });
                        break;
                    }
                }
            }

            if matches!(result, FoundChild::NoMatchingChildren) && any_matching {
                result = if wnohang {
                    FoundChild::NoHang
                } else {
                    FoundChild::NeedBlock
                };
            }
            result
        };

        // Finish deferred cleanup and row frees outside ALL locks.
        match found {
            FoundChild::ReapZombie {
                child_tg,
                child_pid,
                wstatus,
            } => {
                for item in items_to_free {
                    let _ = self.signal_items.free(thread, item);
                }
                if child_wqs_to_destroy.0.is_valid() {
                    let _ = self
                        .wait_table
                        .destroy_queue(child_wqs_to_destroy.0, thread);
                }
                if child_wqs_to_destroy.1.is_valid() {
                    let _ = self
                        .wait_table
                        .destroy_queue(child_wqs_to_destroy.1, thread);
                }
                if old_sh.is_valid() {
                    let _ = self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred);
                }
                self.remove_tgid_index(child_pid);
                self.ptrace.write().unwrap().remove(&child_tg);
                let cpu = self.reap_child_cpu(parent_tg, child_tg);
                let _ = self.thread_groups.free(thread, child_tg);
                Ok(Some(Some(WaitChildResult {
                    pid: child_pid,
                    wstatus,
                    cpu,
                })))
            }
            FoundChild::EventOnly(res) => Ok(Some(Some(res))),
            FoundChild::NoHang => Ok(Some(None)),
            FoundChild::NeedBlock => Ok(None),
            FoundChild::NoMatchingChildren => Err(WaitChildError::Errno(Errno::ECHILD)),
        }
    }
}
