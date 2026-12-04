use super::*;

// ============================================================================
// Readiness Listener Registry & Iterative Deferred FD Teardown
// ============================================================================

type ListenerEntry = (u64, Arc<dyn ReadinessListener>);
type ListenerNotification = (Arc<dyn ReadinessListener>, PollEvents);
type WaitQueueNotification = (Handle<WaitQueue>, PollEvents);

#[derive(Default)]
pub(super) struct WaiterRegistry {
    by_token: HashMap<WaitToken, Vec<ListenerEntry>>,
    token_owner: HashMap<u64, WaitToken>,
}

impl WaiterRegistry {
    pub(super) fn register(
        &mut self,
        token: WaitToken,
        id: u64,
        listener: Arc<dyn ReadinessListener>,
    ) {
        self.by_token.entry(token).or_default().push((id, listener));
        self.token_owner.insert(id, token);
    }

    pub(super) fn unregister(&mut self, id: u64) {
        if let Some(wt) = self.token_owner.remove(&id)
            && let Some(list) = self.by_token.get_mut(&wt)
        {
            list.retain(|(reg_id, _)| *reg_id != id);
            if list.is_empty() {
                self.by_token.remove(&wt);
            }
        }
    }

    pub(super) fn remove_token(&mut self, token: WaitToken) {
        if let Some(list) = self.by_token.remove(&token) {
            for (reg_id, _) in list {
                self.token_owner.remove(&reg_id);
            }
        }
    }
}

impl NetSubsystem {
    // ------------------------------------------------------------------------
    // Deferred Wake Delivery, TX Waker & Waiter Management (Zero Locks Held!)
    // ------------------------------------------------------------------------

    pub(super) fn maybe_wake_tx(&self) {
        let parked = self.timers_parked_until.load(Ordering::SeqCst);
        if parked != 0
            && self.stack.earliest_timer_armed() < parked
            && self
                .timers_parked_until
                .compare_exchange(parked, 0, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        {
            let waker = self.timer_waker.read().unwrap().clone();
            if let Some(w) = waker {
                w();
            }
        }
        if !self.stack.has_pending_tx() {
            return;
        }
        let waker = self.tx_waker.read().unwrap().clone();
        if let Some(w) = waker {
            assert_eq!(
                held_lock_count(),
                0,
                "tx_waker must run with zero kernel locks held"
            );
            w();
        }
    }

    pub(super) fn resolve_tasks(&self) -> Option<Arc<TaskTables>> {
        if let Some(t) = self.tasks.read().unwrap().as_ref().and_then(Weak::upgrade) {
            return Some(t);
        }
        self.vfs
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|v| Arc::clone(v.tasks()))
    }

    /// Validate explicit `SCM_CREDENTIALS` on `AF_UNIX` `sendmsg(2)` (Linux `scm_check_creds`).
    ///
    /// - Negative PIDs always fail with `ESRCH`.
    /// - Naming a PID other than the caller's own requires `CAP_SYS_ADMIN` (`EPERM` if lacking),
    ///   and the target PID must refer to a currently live task (`ESRCH` if absent or reaped).
    pub(super) fn validate_scm_credentials(
        &self,
        thread: &RegisteredThread,
        caller: PeerCredentials,
        req: PeerCredentials,
    ) -> Result<(), Errno> {
        const CAP_SYS_ADMIN_BIT: u64 = 1u64 << 21;
        if req.pid < 0 {
            return Err(Errno::ESRCH);
        }
        if req.pid == 0 || req.pid == caller.pid {
            return Ok(());
        }
        let Some(tasks) = self.resolve_tasks() else {
            return Ok(());
        };
        let caller_pid = caller.pid as u32;
        let target_pid = req.pid as u32;
        let mut caller_seen = false;
        let mut caller_has_sys_admin = false;
        let mut target_alive = false;
        for task_handle in tasks.alive_tasks() {
            let Some(meta) = tasks.task_meta(thread, task_handle) else {
                continue;
            };
            if meta.tgid == caller_pid {
                caller_seen = true;
                if (tasks.caps(task_handle).effective & CAP_SYS_ADMIN_BIT) != 0 {
                    caller_has_sys_admin = true;
                }
            }
            if meta.tgid == target_pid || meta.tid == target_pid {
                target_alive = true;
            }
        }
        if caller_seen && !caller_has_sys_admin {
            return Err(Errno::EPERM);
        }
        if !target_alive {
            return Err(Errno::ESRCH);
        }
        Ok(())
    }

    pub(super) fn resolve_epoll(&self) -> Option<Arc<EpollRegistry>> {
        self.vfs
            .read()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(|v| Arc::clone(v.epoll_registry()))
    }

    pub(super) fn get_or_create_wait_queue(
        &self,
        token: WaitToken,
        thread: &RegisteredThread,
    ) -> Option<Handle<WaitQueue>> {
        if let Some(&wq) = self.wait_queues.read().unwrap().get(&token) {
            return Some(wq);
        }
        let tasks = self.resolve_tasks()?;
        let new_wq = tasks.wait_table().create_queue(thread).ok()?;
        let mut duplicate = None;
        let chosen = {
            let mut map = self.wait_queues.write().unwrap();
            if let Some(&existing) = map.get(&token) {
                duplicate = Some(new_wq);
                existing
            } else {
                map.insert(token, new_wq);
                new_wq
            }
        };
        if let Some(dup) = duplicate {
            tasks.wait_table().destroy_queue(dup, thread);
        }
        Some(chosen)
    }

    pub(super) fn destroy_wait_queue(&self, token: WaitToken, thread: &RegisteredThread) {
        let removed = self.wait_queues.write().unwrap().remove(&token);
        if let Some(wq) = removed
            && let Some(tasks) = self.resolve_tasks()
        {
            tasks.wait_table().destroy_queue(wq, thread);
        }
    }

    pub(super) fn execute_deferred(
        &self,
        mut deferred: DeferredActions,
        vfs_opt: Option<&Vfs>,
        thread_opt: Option<&RegisteredThread>,
    ) {
        if deferred.is_empty() {
            return;
        }
        assert_eq!(
            held_lock_count(),
            0,
            "NetSubsystem::execute_deferred must be called with zero kernel locks held (holding {})",
            held_lock_count()
        );

        // Step 1: Collect & coalesce listener callbacks AND WaitQueue targets under brief read
        // locks, then drop ALL locks before delivering any notifications!
        let (to_notify_listeners, to_notify_wqs): (
            Vec<ListenerNotification>,
            Vec<WaitQueueNotification>,
        ) = if deferred.wakes.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            let mut merged_listeners: Vec<(u64, Arc<dyn ReadinessListener>, PollEvents)> =
                Vec::new();
            let mut idx_by_id: HashMap<u64, usize> = HashMap::new();
            let mut merged_wqs: Vec<(Handle<WaitQueue>, PollEvents)> = Vec::new();
            let mut idx_by_wq: HashMap<Handle<WaitQueue>, usize> = HashMap::new();
            {
                let promoted = self.promoted_tokens.read().unwrap();
                let waiters = self.waiters.read().unwrap();
                let wait_queues = self.wait_queues.read().unwrap();

                let mut push_for_token = |tok: WaitToken, ev: PollEvents| {
                    if let Some(list) = waiters.by_token.get(&tok) {
                        for (reg_id, listener) in list {
                            if let Some(&pos) = idx_by_id.get(reg_id) {
                                merged_listeners[pos].2 |= ev;
                            } else {
                                let pos = merged_listeners.len();
                                idx_by_id.insert(*reg_id, pos);
                                merged_listeners.push((*reg_id, Arc::clone(listener), ev));
                            }
                        }
                    }
                    if let Some(&wq) = wait_queues.get(&tok) {
                        if let Some(&pos) = idx_by_wq.get(&wq) {
                            merged_wqs[pos].1 |= ev;
                        } else {
                            let pos = merged_wqs.len();
                            idx_by_wq.insert(wq, pos);
                            merged_wqs.push((wq, ev));
                        }
                    }
                };

                for wake in deferred.wakes.drain(..) {
                    let ev = readiness_to_poll_events(wake.readiness);
                    if ev.is_empty() {
                        continue;
                    }
                    push_for_token(wake.token, ev);
                    if let Some(&alias) = promoted.get(&wake.token) {
                        push_for_token(alias, ev);
                    }
                }
            }
            (
                merged_listeners
                    .into_iter()
                    .map(|(_, l, ev)| (l, ev))
                    .collect(),
                merged_wqs,
            )
        };

        // Deliver all `ReadinessListener::on_ready` callbacks with ZERO locks held!
        for (listener, ev) in to_notify_listeners {
            listener.on_ready(ev);
        }

        // Notify `TaskTables` `WaitQueue`s and drain deferred `EpollRegistry` wakes strictly
        // with `held_lock_count() == 0` (lock order: none -> WaitQueue(150) -> none -> EpollReady(130)).
        if !to_notify_wqs.is_empty()
            && let Some(tasks) = self.resolve_tasks()
        {
            let tmp_thread;
            let thread: &RegisteredThread = match thread_opt {
                Some(t) => t,
                None => {
                    tmp_thread = tasks.quiescence().register();
                    &tmp_thread
                }
            };
            let mut epoll_deferred = DeferredList::new();
            for (wq, ev) in to_notify_wqs {
                let _ = tasks
                    .wait_table()
                    .notify(wq, ev.bits(), thread, &mut epoll_deferred);
            }
            if !epoll_deferred.is_empty() {
                if let Some(vfs) = vfs_opt {
                    vfs.epoll_registry()
                        .drain_deferred(thread, &mut epoll_deferred);
                } else if let Some(epoll) = self.resolve_epoll() {
                    epoll.drain_deferred(thread, &mut epoll_deferred);
                } else {
                    let _ = tasks
                        .wait_table()
                        .drain_deferred(&mut epoll_deferred, thread, |_| {});
                }
            }
        }

        // Step 2: Release deferred foreign FileDescriptions iteratively with ZERO locks held!
        if !deferred.released_fds.is_empty() {
            let handles: Vec<Handle<FileDescription>> = deferred
                .released_fds
                .drain(..)
                .map(|fd| Handle::<FileDescription>::from_raw_parts(fd.index, fd.generation))
                .collect();
            if let Some(thread) = thread_opt {
                if let Some(vfs) = vfs_opt {
                    self.release_inflight_file_descs(vfs, thread, handles);
                } else {
                    let upgraded = self.vfs.read().unwrap().as_ref().and_then(Weak::upgrade);
                    if let Some(vfs_arc) = upgraded {
                        self.release_inflight_file_descs(&vfs_arc, thread, handles);
                    }
                }
            }
        }
    }

    pub(super) fn register_waiter_token(
        &self,
        token: WaitToken,
        listener: Arc<dyn ReadinessListener>,
    ) -> u64 {
        let reg_id = self.next_waiter_id.fetch_add(1, Ordering::Relaxed);
        self.waiters
            .write()
            .unwrap()
            .register(token, reg_id, listener);
        reg_id
    }

    pub(super) fn unregister_waiter_id(&self, reg_id: u64) {
        self.waiters.write().unwrap().unregister(reg_id);
    }
}
