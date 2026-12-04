use core::sync::atomic::Ordering;
use std::sync::Weak;

use rvisor_kernel_abi::epoll::EPOLLHUP;
use rvisor_kernel_abi::errno::Errno;
use rvisor_kernel_abi::signal::{
    KernelSigAction, SIG_BLOCK, SIG_SETMASK, SIG_UNBLOCK, SIGCONT, SS_DISABLE, SS_ONSTACK, SigSet,
    SignalStack,
};
use rvisor_kernel_core::HostError;
use rvisor_kernel_core::kind::{SignalHandlers, Task, ThreadGroup};
use rvisor_kernel_table::{
    DeferredList, Handle, PrivateOwner, RegisteredThread, RowWriteGuard, held_lock_count,
};

use crate::signal::{
    MINSIGSTKSZ_ARM64, SignalActionTable, is_disposition_ignored, is_uncatchable, is_valid_signal,
};
use crate::wait_queue::{DeferredAction, DeferredItem};

use super::TaskTables;

impl TaskTables {
    // =========================================================================
    // 4a. Blocked Masks, Sigaltstack, and Shareable SignalHandlers (R6 Task Half)
    // =========================================================================

    /// Read a task's current blocked signal mask.
    #[inline]
    pub fn blocked_mask(&self, owner: &PrivateOwner<Task>) -> SigSet {
        self.task_private.get(owner).blocked_sigset()
    }

    /// Set a task's blocked signal mask directly (always strips `SIGKILL`/`SIGSTOP`).
    /// A group signal that the task blocks from now on is offered to the group's other
    /// threads (Linux `retarget_shared_pending`).
    #[inline]
    pub fn set_blocked_mask(&self, owner: &mut PrivateOwner<Task>, mask: SigSet) {
        self.set_signal_masks(owner, mask, SigSet::EMPTY);
    }

    /// Enter `rt_sigtimedwait` for `set`: unblock it so that its signals wake the caller,
    /// and keep it held against senders. Returns the mask to give [`Self::end_sigwait`].
    pub fn begin_sigwait(&self, owner: &mut PrivateOwner<Task>, set: SigSet) -> SigSet {
        let old = self.blocked_mask(owner);
        self.set_signal_masks(owner, SigSet(old.0 & !set.0), set);
        old
    }

    /// Leave `rt_sigtimedwait`: block `old` again and hold nothing more.
    pub fn end_sigwait(&self, owner: &mut PrivateOwner<Task>, old: SigSet) {
        self.set_signal_masks(owner, old, SigSet::EMPTY);
    }

    fn set_signal_masks(&self, owner: &mut PrivateOwner<Task>, mask: SigSet, waited: SigSet) {
        let clean = mask.without_uncatchable();
        let st = self.task_private.get_mut(owner);
        let newly_blocked = clean.0 & !st.blocked_mask;
        st.blocked_mask = clean.0;
        if let Some(a) = self.task_atomics.get_guarded(&self.tasks, owner.handle()) {
            // Held first: a signal blocked before a wait and waited for in it is in
            // `held_mask` before `blocked_mask` drops it, and stays there on the way out.
            a.held_mask
                .store(clean.0 | waited.without_uncatchable().0, Ordering::Release);
            a.blocked_mask.store(clean.0, Ordering::Release);
        }
        if newly_blocked != 0 {
            self.retarget_group_pending(owner.handle(), newly_blocked);
        }
    }

    /// `queue_group_signal` may have chosen `task` as the thread to take a signal from a
    /// mask it read before `task` blocked that signal. Wake the sleepers that still take it.
    fn retarget_group_pending(&self, task: Handle<Task>, newly_blocked: u64) {
        // Pairs with `queue_group_signal`: it publishes pending, fences, then reads masks.
        core::sync::atomic::fence(Ordering::SeqCst);
        let Some(tg) = self.task_tg_owner.owner_of(&self.tasks, task) else {
            return;
        };
        let pending = self
            .tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map_or(0, |a| a.pending_summary.load(Ordering::Acquire));
        let stranded = pending & newly_blocked;
        if stranded == 0 {
            return;
        }
        if let Some(tg_guard) = self.tg_signal_lock.write(&self.thread_groups, tg) {
            self.offer_group_pending(&tg_guard, task, stranded);
        }
    }

    /// Wake the group's other sleepers that take `stranded`, group signals `task` declines.
    pub(crate) fn offer_group_pending(
        &self,
        tg_guard: &RowWriteGuard<'_, ThreadGroup>,
        task: Handle<Task>,
        mut stranded: u64,
    ) {
        let mut cur = tg_guard.read(&self.tg_tasks).head;
        while cur.is_valid() && stranded != 0 {
            let next = self
                .task_tg_links
                .try_read_from_write(tg_guard, &self.task_tg_owner, &self.tasks, cur)
                .map_or(Handle::INVALID, |l| l.next);
            let takes = self
                .task_atomics
                .get_guarded(&self.tasks, cur)
                .map_or(0, |a| stranded & !a.blocked_mask.load(Ordering::Acquire));
            if cur != task && takes != 0 && self.waiters.wake_signal(cur) {
                stranded &= !takes;
            }
            cur = next;
        }
    }

    /// Implement Linux `rt_sigprocmask(how, set, oldset)` for the owning task.
    ///
    /// Always strips `SIGKILL` (9) and `SIGSTOP` (19) and returns the previous
    /// blocked mask.
    pub fn sigprocmask(
        &self,
        owner: &mut PrivateOwner<Task>,
        how: i32,
        set: Option<SigSet>,
    ) -> Result<SigSet, Errno> {
        let old = self.blocked_mask(owner);
        if let Some(new_set) = set {
            let updated = match how {
                SIG_BLOCK => old.union(new_set),
                SIG_UNBLOCK => old.difference(new_set),
                SIG_SETMASK => new_set,
                _ => return Err(Errno::EINVAL),
            };
            self.set_blocked_mask(owner, updated);
        }
        Ok(old)
    }

    /// Save the task's current blocked mask and temporarily replace it (for
    /// `rt_sigsuspend` / `ppoll` / `epoll_pwait`).
    pub fn enter_saved_sigmask(&self, owner: &mut PrivateOwner<Task>, temp_mask: SigSet) -> SigSet {
        let prev = self.blocked_mask(owner);
        {
            let st = self.task_private.get_mut(owner);
            st.saved_sigmask = prev.0;
            st.has_saved_sigmask = 1;
        }
        self.task_restart.get_mut(owner).set_saved_sigmask(prev);
        self.set_blocked_mask(owner, temp_mask);
        prev
    }

    /// Restore a previously saved signal mask (if active), clearing the saved flag.
    pub fn restore_saved_sigmask(&self, owner: &mut PrivateOwner<Task>) -> Option<SigSet> {
        let st = self.task_private.get_mut(owner);
        if st.has_saved_sigmask == 0 {
            return None;
        }
        let saved = SigSet(st.saved_sigmask).without_uncatchable();
        st.has_saved_sigmask = 0;
        st.saved_sigmask = 0;
        self.set_blocked_mask(owner, saved);
        Some(saved)
    }

    /// Query and/or update a task's alternate signal stack (`sigaltstack(2)`).
    ///
    /// Matches Linux descending-stack `on_sig_stack()` and `do_sigaltstack()` semantics:
    /// - `on_stack` holds iff `(ss_sp, ss_sp + ss_size]` contains `current_sp`
    ///   (`current_sp > ss_sp && current_sp - ss_sp <= ss_size`), matching descending stacks
    ///   on `arm64` and `x86_64`.
    /// - Rejects any modification while executing on the altstack with [`Errno::EPERM`].
    /// - Accepts `0`, `SS_DISABLE`, or `SS_ONSTACK` (ignored on input per POSIX/Linux,
    ///   acting as enable), rejecting `SS_DISABLE | SS_ONSTACK` and any unknown flag bits
    ///   with [`Errno::EINVAL`].
    /// - Rejects enabling a stack smaller than `MINSIGSTKSZ_ARM64` with [`Errno::ENOMEM`].
    pub fn sigaltstack(
        &self,
        owner: &mut PrivateOwner<Task>,
        new_ss: Option<SignalStack>,
        current_sp: u64,
    ) -> Result<SignalStack, Errno> {
        let cur = self.task_private.get(owner).signal_stack();
        let on_stack = (cur.flags & SS_DISABLE) == 0
            && cur.size > 0
            && current_sp > cur.sp
            && (current_sp - cur.sp) <= cur.size;

        let mut old = cur;
        if on_stack {
            old.flags |= SS_ONSTACK;
        }

        if let Some(ss) = new_ss {
            if on_stack {
                return Err(Errno::EPERM);
            }
            if ss.flags != 0 && ss.flags != SS_DISABLE && ss.flags != SS_ONSTACK {
                return Err(Errno::EINVAL);
            }
            let st = self.task_private.get_mut(owner);
            if ss.flags == SS_DISABLE {
                st.sigaltstack_sp = 0;
                st.sigaltstack_size = 0;
                st.sigaltstack_flags = SS_DISABLE;
            } else {
                if ss.size < MINSIGSTKSZ_ARM64 {
                    return Err(Errno::ENOMEM);
                }
                st.sigaltstack_sp = ss.sp;
                st.sigaltstack_size = ss.size;
                st.sigaltstack_flags = 0;
            }
        }

        Ok(old)
    }

    /// Query and/or install a signal action (`rt_sigaction(2)`) on `tg`.
    ///
    /// Strictly acquires `LockLevel::ThreadGroupSignal` -> `LockLevel::SignalHandlers`:
    /// - Rejects out-of-range signals (`!(1..=64)`) with [`Errno::EINVAL`].
    /// - Rejects any attempt to modify `SIGKILL` (9) or `SIGSTOP` (19) with
    ///   [`Errno::EINVAL`] (while allowing read-only queries `new_action = None`).
    /// - Strips `SIGKILL`/`SIGSTOP` from `new_action.mask`.
    /// - When setting a signal to `SIG_IGN` (or default-ignore `SIG_DFL`),
    ///   discards pending instances of that signal in `tg` (both group queue
    ///   and all tasks in `tg`).
    pub fn sigaction(
        &self,
        tg: Handle<ThreadGroup>,
        signo: i32,
        new_action: Option<KernelSigAction>,
        thread: &RegisteredThread,
    ) -> Result<KernelSigAction, Errno> {
        if !is_valid_signal(signo) {
            return Err(Errno::EINVAL);
        }
        if new_action.is_some() && is_uncatchable(signo) {
            return Err(Errno::EINVAL);
        }

        let mut discarded_items = Vec::new();
        let old = {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(Errno::ESRCH)?;
            let sh = tg_guard.read(&self.tg_sig_state).signal_handlers;

            if let Some(mut act) = new_action {
                act.mask = act.mask.without_uncatchable();
                let mut sh_guard = self
                    .sh_lock
                    .write(&self.signal_handlers, sh)
                    .ok_or(Errno::ESRCH)?;
                let table = sh_guard.write(&self.sh_actions);
                let prev = table.get(signo);
                table.set(signo, act);
                let ignored = is_disposition_ignored(signo, act);
                if let Some(ign) = self.sh_ignored.get_guarded(&self.signal_handlers, sh) {
                    let bit = SigSet::of(signo).0;
                    if ignored {
                        ign.fetch_or(bit, Ordering::Release);
                    } else {
                        ign.fetch_and(!bit, Ordering::Release);
                    }
                }
                drop(sh_guard);

                if ignored {
                    self.discard_signal_in_group_locked(
                        &mut tg_guard,
                        tg,
                        signo,
                        thread,
                        &mut discarded_items,
                    );
                    if signo == SIGCONT
                        && let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg)
                    {
                        a.stop_generation.fetch_add(1, Ordering::Relaxed);
                    }
                }
                prev
            } else {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, sh)
                    .ok_or(Errno::ESRCH)?;
                sh_guard.read(&self.sh_actions).get(signo)
            }
        };

        for item in discarded_items {
            let _ = self.signal_items.free(thread, item);
        }

        Ok(old)
    }

    /// Return the current [`Handle<SignalHandlers>`] attached to `tg`.
    pub fn thread_group_signal_handlers(
        &self,
        tg: Handle<ThreadGroup>,
    ) -> Option<Handle<SignalHandlers>> {
        let tg_guard = self.tg_signal_lock.read(&self.thread_groups, tg)?;
        Some(tg_guard.read(&self.tg_sig_state).signal_handlers)
    }

    /// The signal-handler table `task`'s thread group uses, read without a lock.
    pub fn task_signal_handlers(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Option<Handle<SignalHandlers>> {
        let tg = self.task_meta(thread, task)?.thread_group;
        self.tg_atomics
            .get_guarded(&self.thread_groups, tg)
            .map(|a| a.signal_handlers_hint.load(Ordering::Acquire))
    }

    /// Read the current reference count of a [`SignalHandlers`] row.
    pub fn signal_handlers_refcount(&self, sh: Handle<SignalHandlers>) -> Option<u32> {
        self.sh_refcount
            .get_guarded(&self.signal_handlers, sh)
            .map(|r| r.load(Ordering::Acquire))
    }

    /// Perform the `execve` signal-handler isolation step on `tg`:
    ///
    /// Allocates a fresh [`SignalHandlers`] row (`refcount = 1`), copies
    /// `SIG_IGN` dispositions while resetting all caught user handlers to
    /// `SIG_DFL`, atomically swaps `tg` onto the new row under
    /// `LockLevel::ThreadGroupSignal`, and decrements the previous handler
    /// set's refcount (deferring row free onto `deferred` if it reaches 0).
    pub fn execve_reset_signal_handlers(
        &self,
        tg: Handle<ThreadGroup>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<Handle<SignalHandlers>, HostError> {
        // Pre-allocate the fresh draft outside the thread-group lock.
        let mut sh_draft = self.signal_handlers.alloc_draft(thread)?;

        let (new_sh, old_sh) = {
            let mut tg_guard = self
                .tg_signal_lock
                .write(&self.thread_groups, tg)
                .ok_or(HostError::NotFound)?;
            let old_sh = tg_guard.read(&self.tg_sig_state).signal_handlers;

            let reset_table = {
                let sh_guard = self
                    .sh_lock
                    .read(&self.signal_handlers, old_sh)
                    .ok_or(HostError::NotFound)?;
                sh_guard.read(&self.sh_actions).reset_for_execve()
            };

            let ignored_mask = reset_table.ignored_mask();
            self.sh_actions.init(&mut sh_draft, reset_table);
            self.sh_refcount
                .init(&sh_draft, |rc| rc.store(1, Ordering::Relaxed));
            self.sh_ignored
                .init(&sh_draft, |ign| ign.store(ignored_mask, Ordering::Relaxed));
            self.sh_signalfd_wq
                .init(&sh_draft, |wq| wq.store(Handle::INVALID, Ordering::Relaxed));
            let new_sh = sh_draft.publish();

            tg_guard.write(&self.tg_sig_state).signal_handlers = new_sh;
            if let Some(a) = self.tg_atomics.get_guarded(&self.thread_groups, tg) {
                a.signal_handlers_hint.store(new_sh, Ordering::Release);
            }
            let mut cur = tg_guard.read(&self.tg_tasks).head;
            while cur.is_valid() {
                if let Some(a) = self.task_atomics.get_guarded(&self.tasks, cur) {
                    a.ptrace_resume_sig.store(0, Ordering::Release);
                }
                cur = self
                    .task_tg_links
                    .try_read_from_write(&tg_guard, &self.task_tg_owner, &self.tasks, cur)
                    .map_or(Handle::INVALID, |l| l.next);
            }
            (new_sh, old_sh)
        };

        if old_sh.is_valid() {
            self.dec_signal_handlers_ref_deferred(old_sh, thread, deferred)?;
        }

        Ok(new_sh)
    }

    // =========================================================================
    // 5. SignalHandlers Refcounting Helpers & Snapshot Flush
    // =========================================================================

    pub(crate) fn alloc_signal_handlers(
        &self,
        actions: SignalActionTable,
        thread: &RegisteredThread,
    ) -> Result<Handle<SignalHandlers>, HostError> {
        let ignored_mask = actions.ignored_mask();
        let mut draft = self.signal_handlers.alloc_draft(thread)?;
        self.sh_actions.init(&mut draft, actions);
        self.sh_refcount
            .init(&draft, |rc| rc.store(1, Ordering::Relaxed));
        self.sh_ignored
            .init(&draft, |ign| ign.store(ignored_mask, Ordering::Relaxed));
        self.sh_signalfd_wq
            .init(&draft, |wq| wq.store(Handle::INVALID, Ordering::Relaxed));
        Ok(draft.publish())
    }

    pub(crate) fn inc_signal_handlers_ref(&self, sh: Handle<SignalHandlers>) -> Option<u32> {
        let rc = self.sh_refcount.get_guarded(&self.signal_handlers, sh)?;
        let prev = rc.fetch_add(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "inc_signal_handlers_ref on zero refcount");
        Some(prev + 1)
    }

    pub(super) fn teardown_signal_handlers(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
        on_action: &mut impl FnMut(DeferredAction),
    ) {
        let wq = self
            .sh_signalfd_wq
            .get_guarded(&self.signal_handlers, sh)
            .map_or(Handle::INVALID, |cell| {
                cell.swap(Self::SIGNALFD_WQ_CLOSED, Ordering::AcqRel)
            });
        if wq.is_valid() {
            let mut wake_def = DeferredList::new();
            // Linux `wake_up_pollfree` (`EPOLLHUP | POLLFREE`): `EPOLLHUP`
            // unconditionally matches every epoll interest and wakes all task
            // sleepers before the queue is destroyed.
            let _ = self.wait_table.notify(wq, EPOLLHUP, thread, &mut wake_def);
            let _ = self.wait_table.destroy_queue(wq, thread);
            if !wake_def.is_empty() {
                debug_assert_eq!(
                    held_lock_count(),
                    0,
                    "signalfd pollfree wakes must be drained with zero kernel locks held"
                );
                let drainer = self
                    .epoll_drainer
                    .read()
                    .unwrap()
                    .as_ref()
                    .and_then(Weak::upgrade);
                if let Some(d) = drainer {
                    d.drain_deferred(thread, &mut wake_def);
                } else {
                    let _ = self
                        .wait_table
                        .drain_deferred(&mut wake_def, thread, on_action);
                }
            }
        }
        let _ = self.signal_handlers.free(thread, sh);
    }

    pub(crate) fn release_signal_handlers_direct(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
    ) {
        if let Some(rc) = self.sh_refcount.get_guarded(&self.signal_handlers, sh) {
            let prev = rc.fetch_sub(1, Ordering::AcqRel);
            debug_assert!(prev > 0, "SignalHandlers refcount underflow");
            if prev == 1 {
                self.teardown_signal_handlers(sh, thread, &mut |_| {});
            }
        }
    }

    /// Decrement `SignalHandlers` refcount; if it reaches 0, push
    /// `DeferredItem::release_signal_handlers` onto `deferred` (never freeing
    /// under a lock).
    pub fn dec_signal_handlers_ref_deferred(
        &self,
        sh: Handle<SignalHandlers>,
        thread: &RegisteredThread,
        deferred: &mut DeferredList,
    ) -> Result<bool, HostError> {
        let Some(rc) = self.sh_refcount.get_guarded(&self.signal_handlers, sh) else {
            return Ok(false);
        };
        let prev = rc.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(prev > 0, "SignalHandlers refcount underflow");
        if prev == 1 {
            deferred.push(
                &self.deferred_pool,
                thread,
                DeferredItem::release_signal_handlers(sh),
            )?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Flush all tables' per-thread magazines and limbo lists for snapshot safe points.
    pub fn flush_for_snapshot(&self, thread: &mut RegisteredThread) {
        self.tasks.flush_for_snapshot(thread);
        self.thread_groups.flush_for_snapshot(thread);
        self.signal_handlers.flush_for_snapshot(thread);
        self.signal_items.flush_for_snapshot(thread);
        self.wait_table.flush_for_snapshot(thread);
        self.futex_table.flush_for_snapshot(thread);
    }
}
