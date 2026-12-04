use core::sync::atomic::Ordering;
use std::sync::Arc;

use rvisor_kernel_arch::arm64::{FpState, GeneralRegs, Regs};
use rvisor_kernel_core::kind::{
    AddressSpace, Credentials, FdTable, FsContext, Namespace, Task, ThreadGroup,
};
use rvisor_kernel_table::{
    ClaimedPrivateGuard, DeferredList, Handle, OwnershipState, ParkedOwner, PrivateOwner,
    RegisteredThread,
};

use crate::regs::{FpExtState, TaskFpState, TaskGeneralRegs, combine_regs, split_regs};
use crate::restart::RestartRecord;
use crate::wait_queue::DeferredAction;

use super::{TaskHandleSet, TaskMeta, TaskPrivateState, TaskTables, ThreadGroupMeta};

impl TaskTables {
    // =========================================================================
    // 2. Metadata, Higher-Kind Handles, Private Columns, and Ownership Protocol
    // =========================================================================

    /// Read immutable [`TaskMeta`] lock-free under an [`OnlinePin`](rvisor_kernel_table::OnlinePin).
    #[inline]
    pub fn task_meta(&self, thread: &RegisteredThread, task: Handle<Task>) -> Option<TaskMeta> {
        let pin = thread.pin();
        self.task_meta.get(&pin, &self.tasks, task).copied()
    }

    /// Read immutable [`ThreadGroupMeta`] lock-free under an [`OnlinePin`](rvisor_kernel_table::OnlinePin).
    #[inline]
    pub fn thread_group_meta(
        &self,
        thread: &RegisteredThread,
        tg: Handle<ThreadGroup>,
    ) -> Option<ThreadGroupMeta> {
        let pin = thread.pin();
        self.tg_meta.get(&pin, &self.thread_groups, tg).copied()
    }

    /// Read a task's current higher-kind handles (`AddressSpace`, `FdTable`,
    /// `FsContext`, `Credentials`, `Namespace`) lock-free.
    pub fn task_handles(
        &self,
        thread: &RegisteredThread,
        task: Handle<Task>,
    ) -> Option<TaskHandleSet> {
        let pin = thread.pin();
        let h = self.task_handles.get(&pin, &self.tasks, task)?;
        Some(TaskHandleSet {
            address_space: h.address_space.load(Ordering::Acquire),
            fd_table: h.fd_table.load(Ordering::Acquire),
            fs_context: h.fs_context.load(Ordering::Acquire),
            credentials: h.credentials.load(Ordering::Acquire),
            namespace: h.namespace.load(Ordering::Acquire),
        })
    }

    /// Atomically swap a task's [`AddressSpace`] handle (e.g. on `execve`),
    /// returning the previous handle.
    pub fn swap_address_space(
        &self,
        task: Handle<Task>,
        new_as: Handle<AddressSpace>,
    ) -> Option<Handle<AddressSpace>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.address_space.swap(new_as, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`FdTable`] handle, returning the previous handle.
    pub fn swap_fd_table(
        &self,
        task: Handle<Task>,
        new_fd: Handle<FdTable>,
    ) -> Option<Handle<FdTable>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.fd_table.swap(new_fd, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`FsContext`] handle, returning the previous handle.
    pub fn swap_fs_context(
        &self,
        task: Handle<Task>,
        new_fs: Handle<FsContext>,
    ) -> Option<Handle<FsContext>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.fs_context.swap(new_fs, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`Credentials`] handle, returning the previous handle.
    pub fn swap_credentials(
        &self,
        task: Handle<Task>,
        new_cred: Handle<Credentials>,
    ) -> Option<Handle<Credentials>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.credentials.swap(new_cred, Ordering::AcqRel))
    }

    /// Atomically swap a task's [`Namespace`] handle, returning the previous handle.
    pub fn swap_namespace(
        &self,
        task: Handle<Task>,
        new_ns: Handle<Namespace>,
    ) -> Option<Handle<Namespace>> {
        let h = self.task_handles.get_guarded(&self.tasks, task)?;
        Some(h.namespace.swap(new_ns, Ordering::AcqRel))
    }

    /// Inspect a task's atomic [`OwnershipState`] (`Unbound`/`Running`/`Parked`/`Claimed`).
    #[inline]
    pub fn ownership_state(&self, task: Handle<Task>) -> Option<OwnershipState> {
        self.task_ownership.state_of(&self.tasks, task)
    }

    /// Park a task's private-row ownership (`Running -> Parked`, `Release`).
    #[inline]
    pub fn park_owner(&self, owner: PrivateOwner<Task>) -> ParkedOwner<Task> {
        owner.park(&self.task_ownership, &self.tasks)
    }

    /// Try once to win back a parked task's private-row ownership (`Parked -> Running`).
    #[inline]
    pub fn try_resume_owner(
        &self,
        parked: ParkedOwner<Task>,
    ) -> Result<PrivateOwner<Task>, ParkedOwner<Task>> {
        parked.try_resume(&self.task_ownership, &self.tasks)
    }

    /// Win back a parked task's private-row ownership (`Parked -> Running`),
    /// waiting until any active [`ClaimedPrivateGuard`] drops.
    #[inline]
    pub fn resume_owner(&self, parked: ParkedOwner<Task>) -> PrivateOwner<Task> {
        parked.resume(&self.task_ownership, &self.tasks)
    }

    /// Attempt to claim a `Parked` task's private row (`Parked -> Claimed`) from
    /// another thread (tracer, `/proc`, snapshot).
    ///
    /// Returns `None` while the task is `Running` (including while offline for
    /// quiescence in guest execution or a wait!) or already `Claimed`.
    #[inline]
    pub fn try_claim_task(&self, task: Handle<Task>) -> Option<ClaimedPrivateGuard<'_, Task>> {
        self.task_ownership.try_claim(&self.tasks, task)
    }

    /// Check for a pending stop request and, if set, transition private-row
    /// ownership `Running -> Parked`, park on [`QuiescenceDomain`](rvisor_kernel_table::QuiescenceDomain) until
    /// [`Self::unpark_all`] / [`WorldStoppedGuard::resume`](crate::WorldStoppedGuard::resume),
    /// then win ownership back (`Parked -> Running`).
    ///
    /// Returns `(owner, did_park)`.
    pub fn park_if_stop_requested(
        &self,
        owner: PrivateOwner<Task>,
        thread: &mut RegisteredThread,
    ) -> (PrivateOwner<Task>, bool) {
        let task = owner.handle();
        if !thread.is_park_requested()
            && !self.is_task_stop_requested(task)
            && !self.is_stw_active()
        {
            return (owner, false);
        }
        self.cpu_clock_stop(task);
        let parked = self.park_owner(owner);
        loop {
            self.waiters.set_parked_for_stop(task, true);
            self.notify_stw_progress();
            if thread.is_park_requested() {
                thread.park_with(|| {});
            }
            {
                let mut st = self.stw_gate.lock().unwrap_or_else(|e| e.into_inner());
                if thread.is_park_requested() {
                    continue;
                }
                if st.stop_active || self.is_task_stop_requested(task) {
                    let domain = Arc::clone(thread.domain());
                    let _offline = thread.go_offline();
                    while (st.stop_active || self.is_task_stop_requested(task))
                        && !domain.is_park_requested()
                    {
                        st = self.stw_cv.wait(st).unwrap_or_else(|e| e.into_inner());
                    }
                    drop(_offline);
                    if st.stop_active
                        || thread.is_park_requested()
                        || self.is_task_stop_requested(task)
                    {
                        continue;
                    }
                }
                self.waiters.set_parked_for_stop(task, false);
            }
            let owner = self.resume_owner(parked);
            self.cpu_clock_start(task);
            return (owner, true);
        }
    }

    // --- Owner accessors for private columns (zero atomic overhead while Running) ---

    #[inline]
    pub fn general_regs<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskGeneralRegs {
        self.task_general_regs.get(owner)
    }

    #[inline]
    pub fn general_regs_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut TaskGeneralRegs {
        self.task_general_regs.get_mut(owner)
    }

    #[inline]
    pub fn fp_state<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskFpState {
        self.task_fp_state.get(owner)
    }

    #[inline]
    pub fn fp_state_mut<'a>(&'a self, owner: &'a mut PrivateOwner<Task>) -> &'a mut TaskFpState {
        self.task_fp_state.get_mut(owner)
    }

    /// Load architecture `(Regs, FpState)` values from the separate
    /// general-register and FP-state columns.
    #[inline]
    pub fn load_regs(&self, owner: &PrivateOwner<Task>) -> (Regs, FpState) {
        combine_regs(
            *self.task_general_regs.get(owner),
            *self.task_fp_state.get(owner),
        )
    }

    /// Store architecture `(Regs, FpState)` values into the separate
    /// general-register and FP-state columns.
    #[inline]
    pub fn store_regs(&self, owner: &mut PrivateOwner<Task>, regs: Regs, fp: FpState) {
        let (general, fp) = split_regs(regs, fp);
        *self.task_general_regs.get_mut(owner) = general;
        *self.task_fp_state.get_mut(owner) = fp;
    }

    /// Store only `GeneralRegs` without touching the separate FP-state column.
    #[inline]
    pub fn store_general_regs(&self, owner: &mut PrivateOwner<Task>, general: GeneralRegs) {
        *self.task_general_regs.get_mut(owner) = TaskGeneralRegs::from_arch(general);
    }

    /// Store only `FpState` into the separate FP-state column.
    #[inline]
    pub fn store_fp_state(&self, owner: &mut PrivateOwner<Task>, fp: FpState) {
        *self.task_fp_state.get_mut(owner) = TaskFpState::from_arch(fp);
    }

    /// Read a task's extended FP/XSAVE state (bytes `512..size` + `feature_mask`),
    /// returning `None` on arm64, FXSAVE-only hosts, or freshly initialized tasks.
    #[inline]
    pub fn fp_ext_state(&self, owner: &PrivateOwner<Task>) -> Option<FpExtState> {
        let map = self.task_fp_ext.read().unwrap();
        map.get(&owner.handle()).cloned()
    }

    /// Read a claimed task's extended FP/XSAVE state (used by snapshot capture).
    #[inline]
    pub fn fp_ext_state_claimed(
        &self,
        claim: &ClaimedPrivateGuard<'_, Task>,
    ) -> Option<FpExtState> {
        let map = self.task_fp_ext.read().unwrap();
        map.get(&claim.handle()).cloned()
    }

    /// Install or clear a task's extended FP/XSAVE state. Passing `None` or an
    /// empty `tail` removes the entry so tasks without extended state occupy 0 bytes.
    #[inline]
    pub fn set_fp_ext_state(&self, owner: &mut PrivateOwner<Task>, ext: Option<FpExtState>) {
        let task = owner.handle();
        match ext {
            Some(ext) if !ext.tail.is_empty() => {
                self.task_fp_ext.write().unwrap().insert(task, ext);
            }
            _ => {
                self.remove_fp_ext_state_by_handle(task);
            }
        }
    }

    /// Clear a task's extended FP/XSAVE state (e.g. on `execve` or signal handler entry).
    #[inline]
    pub fn clear_fp_ext_state(&self, owner: &mut PrivateOwner<Task>) {
        self.remove_fp_ext_state_by_handle(owner.handle());
    }

    /// Remove any extended FP/XSAVE entry for `task` (called on task teardown/free).
    #[inline]
    pub(crate) fn remove_fp_ext_state_by_handle(&self, task: Handle<Task>) {
        // Fast path: avoid taking the write lock when the map has no entry for `task`
        // (always true on arm64 and FXSAVE-only hosts).
        if !self.task_fp_ext.read().unwrap().contains_key(&task) {
            return;
        }
        self.task_fp_ext.write().unwrap().remove(&task);
    }

    /// Number of tasks currently storing out-of-line extended FP/XSAVE state.
    #[inline]
    pub fn fp_ext_entry_count(&self) -> usize {
        self.task_fp_ext.read().unwrap().len()
    }

    #[inline]
    pub fn restart_record<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a RestartRecord {
        self.task_restart.get(owner)
    }

    #[inline]
    pub fn restart_record_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut RestartRecord {
        self.task_restart.get_mut(owner)
    }

    #[inline]
    pub fn private_state<'a>(&'a self, owner: &'a PrivateOwner<Task>) -> &'a TaskPrivateState {
        self.task_private.get(owner)
    }

    #[inline]
    pub fn private_state_mut<'a>(
        &'a self,
        owner: &'a mut PrivateOwner<Task>,
    ) -> &'a mut TaskPrivateState {
        self.task_private.get_mut(owner)
    }

    // --- Claimed accessors for tracer / `/proc` / snapshot threads ---

    #[inline]
    pub fn general_regs_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskGeneralRegs {
        self.task_general_regs.get_claimed(claim)
    }

    #[inline]
    pub fn general_regs_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskGeneralRegs {
        self.task_general_regs.get_claimed_mut(claim)
    }

    #[inline]
    pub fn fp_state_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskFpState {
        self.task_fp_state.get_claimed(claim)
    }

    #[inline]
    pub fn fp_state_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskFpState {
        self.task_fp_state.get_claimed_mut(claim)
    }

    #[inline]
    pub fn restart_record_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a RestartRecord {
        self.task_restart.get_claimed(claim)
    }

    #[inline]
    pub fn restart_record_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut RestartRecord {
        self.task_restart.get_claimed_mut(claim)
    }

    #[inline]
    pub fn private_state_claimed<'a>(
        &'a self,
        claim: &'a ClaimedPrivateGuard<'_, Task>,
    ) -> &'a TaskPrivateState {
        self.task_private.get_claimed(claim)
    }

    #[inline]
    pub fn private_state_claimed_mut<'a>(
        &'a self,
        claim: &'a mut ClaimedPrivateGuard<'_, Task>,
    ) -> &'a mut TaskPrivateState {
        self.task_private.get_claimed_mut(claim)
    }

    /// Drain the task's private table-backed [`DeferredList`] with zero kernel
    /// locks held (`held_lock_count() == 0`).
    ///
    /// Automatically frees any `DeferredAction::ReleaseSignalHandlers` rows
    /// and invokes `on_action` for every remaining action (`EpollWake`,
    /// `AsyncWake`, `ReleaseObject`).
    pub fn drain_task_deferred(
        &self,
        owner: &mut PrivateOwner<Task>,
        thread: &RegisteredThread,
        mut on_action: impl FnMut(DeferredAction),
    ) -> usize {
        let mut list = core::mem::replace(
            &mut self.task_private.get_mut(owner).deferred,
            DeferredList::new(),
        );
        self.drain_deferred_list(&mut list, thread, &mut on_action)
    }

    /// Drain an arbitrary caller-owned [`DeferredList`] with zero locks held.
    pub fn drain_deferred_list(
        &self,
        deferred: &mut DeferredList,
        thread: &RegisteredThread,
        mut on_action: impl FnMut(DeferredAction),
    ) -> usize {
        self.wait_table
            .drain_deferred(deferred, thread, |action| match action {
                DeferredAction::ReleaseSignalHandlers(sh) => {
                    self.teardown_signal_handlers(sh, thread, &mut on_action);
                }
                other => on_action(other),
            })
    }
}
