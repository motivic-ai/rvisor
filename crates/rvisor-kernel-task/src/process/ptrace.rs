use core::sync::atomic::Ordering;

use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{SIGSTOP, SIGTRAP, SigInfo};
use rvisor_kernel_core::kind::{Task, ThreadGroup};
use rvisor_kernel_table::{Handle, RegisteredThread};

use crate::signal::is_valid_signal;
use crate::tables::{GROUP_STOPPED, TaskTables};

use super::{
    PTRACE_EVENT_EXEC, PTRACE_O_MASK, PTRACE_O_TRACEEXEC, PtraceState, WAIT_EVENT_STOPPED,
};

impl TaskTables {
    // =========================================================================
    // Ptrace State Management (`ptrace(2)`)
    // =========================================================================

    /// Return the ptrace attachment state of `tg`, if traced.
    #[inline]
    pub fn ptrace_state(&self, tg: Handle<ThreadGroup>) -> Option<PtraceState> {
        self.ptrace.read().unwrap().get(&tg).copied()
    }

    /// Return the tracing thread group of `tg`, or `Handle::INVALID` if untraced.
    #[inline]
    pub fn ptrace_tracer(&self, tg: Handle<ThreadGroup>) -> Handle<ThreadGroup> {
        self.ptrace_state(tg)
            .map_or(Handle::INVALID, |st| st.tracer)
    }

    /// Whether `tg` is currently traced via `ptrace(2)`.
    #[inline]
    pub fn is_traced(&self, tg: Handle<ThreadGroup>) -> bool {
        self.ptrace_tracer(tg).is_valid()
    }

    /// `ptrace(PTRACE_TRACEME)`: mark caller `tg` as traced by its parent.
    pub fn ptrace_traceme(&self, tg: Handle<ThreadGroup>) -> Result<(), Errno> {
        let pt_guard = self.process_tree_lock.read();
        let parent = self
            .tg_tree
            .read_with(&pt_guard, &self.thread_groups, tg)
            .map_or(Handle::INVALID, |l| l.parent);
        if !parent.is_valid() || !self.is_alive_locked(&pt_guard, parent) {
            return Err(Errno::EPERM);
        }
        let mut pmap = self.ptrace.write().unwrap();
        if pmap.contains_key(&tg) {
            return Err(Errno::EPERM);
        }
        pmap.insert(
            tg,
            PtraceState {
                tracer: parent,
                options: 0,
                stop_event: 0,
            },
        );
        Ok(())
    }

    /// `ptrace(PTRACE_ATTACH | PTRACE_SEIZE)`: attach `tracer` to `target`.
    pub fn ptrace_attach(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        send_sigstop: bool,
        thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        if tracer == target {
            return Err(Errno::EPERM);
        }
        {
            let pt_guard = self.process_tree_lock.read();
            if !self.is_alive_locked(&pt_guard, target) {
                return Err(Errno::ESRCH);
            }
            let mut pmap = self.ptrace.write().unwrap();
            if pmap.contains_key(&target) {
                return Err(Errno::EPERM);
            }
            pmap.insert(
                target,
                PtraceState {
                    tracer,
                    options: 0,
                    stop_event: 0,
                },
            );
        }
        if send_sigstop {
            let _ = self.queue_group_signal(target, SIGSTOP, SigInfo::default(), thread);
        }
        Ok(())
    }

    /// `ptrace(PTRACE_SETOPTIONS)`: configure `PTRACE_O_*` options on a stopped tracee.
    pub fn ptrace_setoptions(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        options: u32,
    ) -> Result<(), Errno> {
        if (options & !PTRACE_O_MASK) != 0 {
            return Err(Errno::EINVAL);
        }
        if !self.is_group_stopped(target) {
            return Err(Errno::ESRCH);
        }
        let mut pmap = self.ptrace.write().unwrap();
        let Some(st) = pmap.get_mut(&target) else {
            return Err(Errno::ESRCH);
        };
        if st.tracer != tracer {
            return Err(Errno::ESRCH);
        }
        st.options = options;
        Ok(())
    }

    /// `ptrace(PTRACE_CONT | PTRACE_DETACH)`: resume a stopped tracee, optionally
    /// substituting `sig` on the trapped thread (or detaching when `detach == true`).
    pub fn ptrace_cont(
        &self,
        tracer: Handle<ThreadGroup>,
        target: Handle<ThreadGroup>,
        sig: i32,
        detach: bool,
        _thread: &RegisteredThread,
    ) -> Result<(), Errno> {
        if sig != 0 && !is_valid_signal(sig) {
            return Err(Errno::EIO);
        }
        if !self.is_group_stopped(target) {
            return Err(Errno::ESRCH);
        }
        {
            let mut pmap = self.ptrace.write().unwrap();
            let Some(st) = pmap.get_mut(&target) else {
                return Err(Errno::ESRCH);
            };
            if st.tracer != tracer {
                return Err(Errno::ESRCH);
            }
            if detach {
                pmap.remove(&target);
            } else {
                st.stop_event = 0;
            }
        }
        let tasks_to_wake = self.ptrace_clear_group_stop(target, sig);
        for t in tasks_to_wake {
            self.waiters.wake_event(t);
        }
        Ok(())
    }

    /// Clear a ptrace-stopped group's stop state, per-task stop-participation
    /// marks, and synthetic sibling `SIGSTOP`s without waking the threads yet.
    /// When `substitute_sig != 0`, records it on the trapped task under
    /// `tg_signal_lock` before clearing `GROUP_STOPPED` so the tracee substitutes
    /// it on exit from the stop.
    fn ptrace_clear_group_stop(
        &self,
        tg: Handle<ThreadGroup>,
        substitute_sig: i32,
    ) -> Vec<Handle<Task>> {
        let mut pt_guard = self.process_tree_lock.write();
        if let Some(lc) = self
            .tg_lifecycle
            .write_with(&mut pt_guard, &self.thread_groups, tg)
        {
            lc.stop_signal = 0;
            lc.wait_event_flags &= !WAIT_EVENT_STOPPED;
        }
        if let Some(mut tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
            let stop_task = self
                .tg_atomics
                .get_guarded(&self.thread_groups, tg)
                .map_or(Handle::INVALID, |a| {
                    a.stop_task.swap(Handle::INVALID, Ordering::AcqRel)
                });
            if substitute_sig != 0 {
                let target_task = if stop_task.is_valid()
                    && self.task_tg_owner.owner_of(&self.tasks, stop_task) == Some(tg)
                {
                    stop_task
                } else {
                    tg_guard.read(&self.tg_tasks).head
                };
                if target_task.is_valid()
                    && let Some(a) = self.task_atomics.get_guarded(&self.tasks, target_task)
                {
                    a.ptrace_resume_sig.store(substitute_sig, Ordering::Release);
                }
            }
            let st = tg_guard.write(&self.tg_sig_state);
            if st.stopped & GROUP_STOPPED != 0 {
                st.stop_continue_epoch = st.stop_continue_epoch.wrapping_add(1);
            }
            st.stopped = 0;
            st.stop_signal = 0;
            self.clear_group_stop_pending_locked(&mut tg_guard, true);
            let mut v = Vec::new();
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                v.push(cur);
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            v
        } else {
            Vec::new()
        }
    }

    /// Resume a ptrace-stopped group without emitting a `WCONTINUED` event.
    pub(crate) fn ptrace_resume_group(&self, tg: Handle<ThreadGroup>) {
        let tasks_to_wake = self.ptrace_clear_group_stop(tg, 0);
        for t in tasks_to_wake {
            self.waiters.wake_event(t);
        }
    }

    /// Record a post-`execve` ptrace stop on `tg` if traced. Returns `Some(SIGTRAP)`
    /// when the caller must park in a ptrace stop (setting `PTRACE_EVENT_EXEC` when
    /// `PTRACE_O_TRACEEXEC` is enabled).
    pub fn ptrace_prepare_exec_stop(&self, tg: Handle<ThreadGroup>) -> Option<i32> {
        let mut pmap = self.ptrace.write().unwrap();
        let st = pmap.get_mut(&tg)?;
        st.stop_event = if (st.options & PTRACE_O_TRACEEXEC) != 0 {
            PTRACE_EVENT_EXEC
        } else {
            0
        };
        Some(SIGTRAP)
    }
}
