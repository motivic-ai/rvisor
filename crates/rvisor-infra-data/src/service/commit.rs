use super::*;

impl DataService {
    /// Perform a linearizable consensus read barrier (`ReadIndex`) and synchronize this
    /// service's catalog and primitive state from the replicated log / Raft state machine.
    ///
    /// Returns the highest applied log index after synchronization.
    pub fn recover_leadership(&self) -> Result<u64, DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.recover_leadership_locked(self.log.leader_term().0)
    }

    pub(super) fn invalidate_replicated_serving_state(&self, pre_applied: Option<u64>) {
        if !self.log.is_replicated() {
            return;
        }
        let term = self.log.leader_term().0;
        let advanced_before = pre_applied.is_some_and(|before| {
            !self.log.has_state_snapshot()
                && *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()) > before
        });
        let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
        st.epoch = st.epoch.wrapping_add(1);
        st.ambiguous_term = term;
        if advanced_before {
            st.snapshotless_reset_needed = true;
        }
        self.force_sync_pending.store(true, Ordering::Release);
        self.synced_leader_term.store(0, Ordering::Release);
    }

    fn recover_leadership_locked(&self, term: u64) -> Result<u64, DataError> {
        let (epoch, same_term_ambiguous) = {
            let st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            (st.epoch, term != 0 && st.ambiguous_term == term)
        };
        let _barrier = if same_term_ambiguous {
            self.log.quorum_barrier()?
        } else {
            self.log.linearize_barrier()?
        };
        let applied = self.sync_from_log_inner(true)?;
        if self.log.is_replicated() && (self.log.leader_term().0 != term || !self.log.is_leader()) {
            return Err(self.leadership_error("leadership changed during synchronization"));
        }
        let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
        if st.epoch == epoch && !st.snapshotless_reset_needed {
            st.ambiguous_term = 0;
            self.synced_leader_term.store(term, Ordering::Release);
        }
        Ok(applied)
    }

    /// Synchronize this service's in-memory catalog and primitives from `self.log`'s latest
    /// state snapshot (if available) plus any newer committed log entries.
    pub fn sync_from_log(&self) -> Result<u64, DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if !self.log.is_replicated() {
            return self.sync_from_log_inner(false);
        }
        if self.log.is_leader() {
            let term = self.log.leader_term().0;
            if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
                // A leader in sync has nothing to take from the log. The index it reports is
                // one its objects have reached: every write at or below it had a slot or a
                // gate when the index was read, and the walk waits for those.
                let reached = *self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
                self.settle_catalog(false)?;
                return Ok(reached);
            }
            return self.recover_leadership_locked(term);
        }
        self.sync_follower_locked()
    }

    pub(super) fn sync_from_log_as_follower(&self) -> Result<(), DataError> {
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if self.log.is_leader() {
            return self.ensure_leader_synced_locked().map(drop);
        }
        self.sync_follower_locked().map(drop)
    }

    fn sync_follower_locked(&self) -> Result<u64, DataError> {
        let prior = self.synced_leader_term.swap(0, Ordering::AcqRel);
        self.sync_from_log_inner(prior != 0 || self.force_sync_pending.load(Ordering::Acquire))
            .inspect_err(|_| {
                // The next follower read must retry the replacement even at the same index.
                self.synced_leader_term.store(prior, Ordering::Release);
            })
    }

    fn settle_catalog(&self, replacing: bool) -> Result<(), DataError> {
        let entries = {
            // A create that checked its admitted term must finish publishing before this walk.
            let _catalog = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            self.apply_queues.live_entries()
        };
        let snapshotless_reset = self
            .resync_state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .snapshotless_reset_needed;
        let retire = replacing && (self.log.has_state_snapshot() || snapshotless_reset);
        for entry in entries {
            let _gate = entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner());
            if retire {
                entry.retire_resynced();
            }
            entry.pending_applies.wait_empty(self)?;
        }
        Ok(())
    }

    pub(super) fn sync_from_log_inner(
        &self,
        force_snapshot_replace: bool,
    ) -> Result<u64, DataError> {
        let (epoch, snapshotless_reset) = {
            let st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            (
                st.epoch,
                force_snapshot_replace && self.log.is_replicated() && st.snapshotless_reset_needed,
            )
        };
        if force_snapshot_replace && self.log.is_replicated() {
            self.force_sync_pending.store(true, Ordering::Release);
            self.synced_leader_term.store(0, Ordering::Release);
            self.settle_catalog(true)?;
        }
        let mut ready = self.fences_ready.write().unwrap_or_else(|e| e.into_inner());
        let mut recovery = self
            .local_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut applied_guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
        let mut max_applied = *applied_guard;

        if let Some((snap_idx, snap_bytes)) = self.log.state_snapshot()? {
            if force_snapshot_replace || !*ready || snap_idx > max_applied {
                let (restored_idx, _restored_term) =
                    self.restore_snapshot_unlocked(&snap_bytes, recovery.as_mut())?;
                *ready = false;
                max_applied = restored_idx.max(snap_idx);
                *applied_guard = max_applied;
            }
        } else if snapshotless_reset {
            self.reset_serving_state_unlocked(recovery.as_mut());
            *ready = false;
            max_applied = 0;
            *applied_guard = 0;
        }

        let start_from = max_applied.saturating_add(1);
        let entries = self.log.replay_from(start_from)?;
        // A compacted prefix can contain the fenced OPEN that owns a CREATE in this tail.
        let mut base = recovery.as_mut().filter(|base| {
            entries
                .first()
                .is_some_and(|entry| entry.index == base.replayed_through.saturating_add(1))
        });
        for entry in entries {
            if entry.index <= max_applied {
                continue;
            }
            let replay_mode = if self.log.is_replicated() {
                SessionReplayMode::Strict
            } else if let Some(b) = base.as_mut() {
                SessionReplayMode::LocalTrackUnattached(&mut b.unattached)
            } else {
                SessionReplayMode::LocalCompactedPrefix
            };
            match self.apply_wal_command_at(entry.index, &entry.payload, None, replay_mode) {
                Ok(()) | Err(WalApplyError::Rejected(_)) => {}
                Err(WalApplyError::Decode(err)) => {
                    if let Some(base) = base {
                        base.replayed_through = max_applied;
                    }
                    *applied_guard = max_applied;
                    return Err(DataError::InvalidFrame(wal_decode_message(
                        entry.index,
                        &err,
                    )));
                }
                Err(WalApplyError::Storage(err)) => {
                    if let Some(base) = base {
                        base.replayed_through = max_applied;
                    }
                    *applied_guard = max_applied;
                    return Err(err);
                }
            }
            max_applied = entry.index;
        }
        if let Some(base) = base {
            base.replayed_through = max_applied;
        }
        *applied_guard = max_applied;
        *ready = true;
        {
            let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            if st.epoch == epoch && (!st.snapshotless_reset_needed || snapshotless_reset) {
                self.force_sync_pending.store(false, Ordering::Release);
                if snapshotless_reset {
                    st.snapshotless_reset_needed = false;
                }
            }
        }
        Ok(max_applied)
    }

    /// Fast-path leader term check: on single-node local WAL or steady-state Raft leadership
    /// costs a single atomic load; on leadership takeover into a strictly higher Raft term,
    /// linearizes via `ReadIndex` and restores the authoritative committed snapshot once.
    pub(super) fn ensure_leader_synced(&self) -> Result<u64, DataError> {
        if !self.log.is_replicated() {
            return Ok(0);
        }
        self.log.check_leader()?;
        let term = self.log.leader_term().0;
        if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
            return Ok(term);
        }
        let _sync_guard = self
            .failover_sync_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        self.ensure_leader_synced_locked()
    }

    fn ensure_leader_synced_locked(&self) -> Result<u64, DataError> {
        let term = self.log.leader_term().0;
        if term != 0 && self.synced_leader_term.load(Ordering::Acquire) == term {
            return Ok(term);
        }
        if !self.log.is_leader() {
            return Err(self.leadership_error("leadership changed during synchronization"));
        }
        self.recover_leadership_locked(term).map(|_| term)
    }

    pub(super) fn term_stands(&self, term: u64, answer: &Result<(), DataError>) -> bool {
        // These two statuses can depend on object state. A same-term recovery preserves them,
        // but an election can invalidate them.
        let validation = matches!(
            answer,
            Err(DataError::InvalidArgument(_) | DataError::InvalidFrame(_))
        );
        term == 0
            || (self.log.leader_term().0 == term
                && (validation || self.synced_leader_term.load(Ordering::Acquire) == term))
    }

    /// A zero term requires only the barrier. A catalog answer also needs its admission term.
    pub(super) fn confirm_local_answer(
        &self,
        term: u64,
        answer: &Result<(), DataError>,
        unlogged_effect: bool,
    ) -> Result<(), DataError> {
        let confirmation = self.log.linearize_barrier().and_then(|_| {
            if self.term_stands(term, answer) {
                Ok(())
            } else {
                Err(self.leadership_error("admission term no longer stands"))
            }
        });
        confirmation.map_err(|err| {
            if unlogged_effect {
                DataError::Timeout(format!("could not confirm the unlogged change: {err}"))
            } else {
                err
            }
        })
    }

    pub(super) fn leadership_error(&self, msg: &str) -> DataError {
        let leader_addr = match self.log.check_leader() {
            Err(DataError::NotLeader { leader_addr, .. }) => leader_addr,
            _ => String::new(),
        };
        DataError::NotLeader {
            leader_addr,
            msg: msg.into(),
        }
    }

    /// Persist `WAL_CMD_DELETE_OBJECT` if `entry` has been logged to the WAL (prevents reaped or
    /// deleted durable objects from resurrecting after crash/restart).
    pub(super) fn persist_delete_if_logged(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
    ) -> Result<bool, DataError> {
        if entry.is_remote_global(&self.cfg.region_name) {
            return Ok(false);
        }
        let _gate = self.durable_gate_for_delete(ctx, entry)?;
        entry.pending_applies.wait_empty(self)?;
        let logged = *entry
            .wal_create_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let must_log_delete = logged
            || (self.log.is_replicated() && entry.create_append_timed_out.load(Ordering::Acquire));
        if must_log_delete {
            let mut w = BinWriter::with_capacity(16);
            w.write_u8(WAL_CMD_DELETE_OBJECT);
            w.write_u64(entry.meta.object_id);
            if let Err(err) = self.commit_wal_bytes(ctx, w.as_slice()) {
                if err.outcome_unknown() {
                    entry.retire_if_live(Retirement::DeleteUnconfirmed);
                }
                return Err(err);
            }
            entry.retire_confirmed_deleted();
        }
        Ok(must_log_delete)
    }

    pub(super) fn inline_wal_values(&self) -> bool {
        self.log.is_replicated()
    }

    pub(super) fn timed_gate_wait<T>(&self, lock: impl FnOnce() -> T) -> T {
        let started = self.cfg.time_durable_writes.then(Instant::now);
        let result = lock();
        if let Some(started) = started {
            self.durable_timing
                .gate_wait_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        result
    }

    pub(super) fn lock_gate<'a>(&self, entry: &'a ObjectEntry) -> MutexGuard<'a, DurableGate> {
        self.timed_gate_wait(|| entry.durable_gate.lock().unwrap_or_else(|e| e.into_inner()))
    }

    pub(super) fn durable_gate<'a>(
        &self,
        ctx: &RequestCtx,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(ctx, entry, false, || self.lock_gate(entry))
    }

    fn durable_gate_for_delete<'a>(
        &self,
        ctx: &RequestCtx,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(ctx, entry, true, || self.lock_gate(entry))
    }

    pub(super) fn durable_gate_with<'a>(
        &self,
        ctx: &RequestCtx,
        entry: &'a ObjectEntry,
        lock: impl FnOnce() -> MutexGuard<'a, DurableGate>,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        self.durable_gate_inner(ctx, entry, false, lock)
    }

    fn durable_gate_inner<'a>(
        &self,
        ctx: &RequestCtx,
        entry: &'a ObjectEntry,
        allow_delete_retry: bool,
        lock: impl FnOnce() -> MutexGuard<'a, DurableGate>,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        if self.cfg.time_durable_writes {
            self.durable_timing
                .gate_waits
                .fetch_add(1, Ordering::Relaxed);
        }
        let mut gate = lock();
        if self.is_shutdown() {
            return Err(DataError::Draining("service is shutting down".into()));
        }
        match entry.retirement() {
            Some(Retirement::Deleted) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::Unconfirmed) if !(allow_delete_retry && self.log.is_replicated()) => {
                return Err(DataError::NotFound(format!(
                    "creation of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::DeleteUnconfirmed) if !allow_delete_retry => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Unconfirmed | Retirement::DeleteUnconfirmed) | None => {}
        }
        let admitted = ctx.admitted_term;
        if admitted != 0
            && (self.synced_leader_term.load(Ordering::Acquire) != admitted
                || (self.log.has_state_snapshot()
                    && entry.synced_term != 0
                    && entry.synced_term != admitted))
        {
            return Err(
                self.leadership_error("object is no longer synchronized for the admitted term")
            );
        }
        if self.log.is_replicated() {
            if admitted == 0 && self.synced_leader_term.load(Ordering::Acquire) == 0 {
                return Err(self.leadership_error("catalog synchronization is in progress"));
            }
            let applies = &entry.pending_applies;
            if gate.serial_pending || applies.refused.load(Ordering::Acquire) {
                // Slots behind a refused one inherit its generation and are refused in turn.
                // Let them drain so the next submission starts from the current generation.
                applies.wait_empty(self)?;
                applies.refused.store(false, Ordering::Release);
                gate.serial_pending = false;
            }
            (gate.generation, gate.dependency) = applies.submission_generation(self.log.as_ref());
        }
        Ok(gate)
    }

    /// Non-blocking variant of [`Self::durable_gate`] that also requires `entry.pending_applies`
    /// to be empty after a non-blocking drain. Returns `DataError::TxConflict` immediately if
    /// another durable write holds the gate or has pending/parked applies, so cross-region CRDT
    /// sync retries on the next pass without stalling or counting as lost connectivity.
    pub(super) fn try_durable_gate<'a>(
        &self,
        ctx: &RequestCtx,
        entry: &'a ObjectEntry,
    ) -> Result<MutexGuard<'a, DurableGate>, DataError> {
        if self.cfg.time_durable_writes {
            self.durable_timing
                .gate_waits
                .fetch_add(1, Ordering::Relaxed);
        }
        let mut gate = match entry.durable_gate.try_lock() {
            Ok(guard) => guard,
            Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                return Err(DataError::TxConflict(
                    "object is busy; retry cross-region sync".into(),
                ));
            }
        };
        if self.is_shutdown() {
            return Err(DataError::Draining("service is shutting down".into()));
        }
        match entry.retirement() {
            Some(Retirement::Deleted) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::Unconfirmed) => {
                return Err(DataError::NotFound(format!(
                    "creation of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::DeleteUnconfirmed) => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            None => {}
        }
        let admitted = ctx.admitted_term;
        if admitted != 0
            && (self.synced_leader_term.load(Ordering::Acquire) != admitted
                || (self.log.has_state_snapshot()
                    && entry.synced_term != 0
                    && entry.synced_term != admitted))
        {
            return Err(
                self.leadership_error("object is no longer synchronized for the admitted term")
            );
        }
        if self.log.is_replicated() {
            if admitted == 0 && self.synced_leader_term.load(Ordering::Acquire) == 0 {
                return Err(self.leadership_error("catalog synchronization is in progress"));
            }
            let applies = &entry.pending_applies;
            if !applies.try_drain_empty() {
                return Err(DataError::TxConflict(
                    "object has pending durable writes; retry cross-region sync".into(),
                ));
            }
            if gate.serial_pending || applies.refused.load(Ordering::Acquire) {
                applies.refused.store(false, Ordering::Release);
                gate.serial_pending = false;
            }
            (gate.generation, gate.dependency) = applies.submission_generation(self.log.as_ref());
        } else if !entry.pending_applies.try_drain_empty() {
            return Err(DataError::TxConflict(
                "object has pending durable writes; retry cross-region sync".into(),
            ));
        }
        Ok(gate)
    }

    pub(super) fn timed_commit<T>(
        &self,
        ctx: &mut RequestCtx,
        commit: impl FnOnce(&RequestCtx) -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        let started = self.cfg.time_durable_writes.then(Instant::now);
        let res = commit(ctx);
        ctx.confirmed = true;
        if let Some(started) = started {
            let t = &self.durable_timing;
            t.commits.fetch_add(1, Ordering::Relaxed);
            t.commit_ns
                .fetch_add(started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        }
        res
    }

    pub(super) fn serving_fences(&self) -> Result<std::sync::RwLockReadGuard<'_, bool>, DataError> {
        let ready = self.fences_ready.read().unwrap_or_else(|e| e.into_inner());
        if !*ready {
            return Err(DataError::Draining(
                "job fences are awaiting log recovery".into(),
            ));
        }
        Ok(ready)
    }

    /// Keep the compare and the WAL handoff on the same side of any raise.
    pub(super) fn order_job_write<T>(
        &self,
        job_caller: Option<JobCallerInfo>,
        append: impl FnOnce() -> Result<T, DataError>,
    ) -> Result<T, DataError> {
        if let Some(info) = job_caller {
            let _view = self.serving_fences()?;
            let cell = self.fence_cell(info.job_id);
            let _order = cell.order.read().unwrap_or_else(|e| e.into_inner());
            self.check_expiry(info.job_id, info.not_after_unix_ms)?;
            self.compare_grant_fence(info.job_id, info.fence)?;
            return append();
        }
        append()
    }

    pub(super) fn commit_wal_bytes(
        &self,
        ctx: &mut RequestCtx,
        wal_payload: &[u8],
    ) -> Result<u64, DataError> {
        let pre_applied = (self.log.is_replicated() && !self.log.has_state_snapshot())
            .then(|| *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()));
        let idx = self.order_job_write(ctx.job_caller, || {
            ctx.confirmed = true;
            let res = self.timed_commit(ctx, |ctx| match ctx.admitted_term {
                0 => self.log.append(wal_payload),
                term => self.log.append_for_term(wal_payload, LeaderTerm(term)),
            });
            match &res {
                Ok(_) => ctx.proposed = true,
                Err(err) if err.outcome_unknown() => {
                    ctx.proposed = true;
                    self.invalidate_replicated_serving_state(pre_applied);
                }
                Err(_) => {}
            }
            res
        })?;
        if self.log.is_replicated() {
            self.set_applied_index(idx);
        }
        Ok(idx)
    }

    /// Replicate any locally-expired sequences for a WAL-tracked queue in bounded batches so the
    /// replicated state machine and snapshots do not retain expired messages indefinitely.
    pub(super) fn flush_queue_expired_seqs(
        &self,
        ctx: &mut RequestCtx,
        entry: &Arc<ObjectEntry>,
        queue: &QueueObject,
    ) {
        if !entry.logged_in_wal_fast.load(Ordering::Acquire) || !queue.has_pending_expired_seqs() {
            return;
        }
        loop {
            let Ok(gate) = self.durable_gate(ctx, entry) else {
                break;
            };
            let seqs = queue.try_claim_pending_expired_seqs(MAX_QUEUE_EXPIRE_WAL_BATCH, &[]);
            if seqs.is_empty() {
                break;
            }
            let len = seqs.len();
            let wal = encode_queue_expire_seqs_wal(entry.meta.object_id, &seqs);
            let expire_guard = OwnedExpireFlushGuard::new(Arc::clone(entry), seqs);
            let Ok(enqueued) = self.enqueue_pipelined_under_gate(
                ctx,
                entry,
                gate,
                PipelinedWalPayload {
                    prefix: &[],
                    payload: &wal,
                },
                move || {
                    expire_guard.commit();
                },
            ) else {
                break;
            };
            if self.finish_pipelined_commit(ctx, entry, enqueued).is_err() {
                break;
            }
            if len < MAX_QUEUE_EXPIRE_WAL_BATCH {
                break;
            }
        }
    }

    #[inline]
    pub(super) fn current_entry_term(&self) -> u64 {
        if self.log.is_replicated() {
            self.log.leader_term().0
        } else {
            0
        }
    }

    #[inline]
    /// The term a pipelined write through `entry` is pinned to. Taking leadership on a log with
    /// snapshots replaces every entry, so an entry is good for the term it was built in and a
    /// write through an older one must be refused. A log without snapshots keeps its entries
    /// across terms and uses the request's admission term instead.
    pub(super) fn expected_entry_term(
        &self,
        ctx: &RequestCtx,
        entry: &ObjectEntry,
    ) -> Option<LeaderTerm> {
        (self.log.has_state_snapshot() && entry.synced_term != 0)
            .then_some(LeaderTerm(entry.synced_term))
            .or_else(|| {
                let term = ctx.admitted_term;
                (term != 0).then_some(LeaderTerm(term))
            })
    }

    #[inline]
    pub(super) fn wait_replicated_read_applies(
        &self,
        entry: &ObjectEntry,
        stale_ok: bool,
    ) -> Result<(), DataError> {
        if self.log.is_replicated() && !stale_ok {
            entry
                .pending_applies
                .wait_in_flight(Some(self.log.as_ref()))?;
        }
        Ok(())
    }

    /// Execute an unconditional durable mutation with strict log-before-mutate AND strict
    /// log-submission apply order, sharing commits across concurrent threads on the same object
    /// in both Raft and local `fdatasync` WAL modes.
    pub(super) fn commit_ordered_durable<R: Send + 'static>(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
        wal_payload: &[u8],
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, DataError> {
        self.commit_ordered_durable_prefixed(ctx, entry, &[], wal_payload, apply_fn)
    }

    pub(super) fn commit_ordered_durable_prefixed<R: Send + 'static>(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
        wal_prefix: &[u8],
        wal_payload: &[u8],
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<R, DataError> {
        let gate = self.durable_gate(ctx, entry)?;
        let enqueued = self.enqueue_pipelined_under_gate(
            ctx,
            entry,
            gate,
            PipelinedWalPayload {
                prefix: wal_prefix,
                payload: wal_payload,
            },
            apply_fn,
        )?;
        self.finish_pipelined_commit(ctx, entry, enqueued)
    }

    pub(super) fn enqueue_pipelined_under_gate<'a, R: Send + 'static>(
        &'a self,
        ctx: &mut RequestCtx,
        entry: &'a ObjectEntry,
        gate: MutexGuard<'_, DurableGate>,
        wal: PipelinedWalPayload<'_>,
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<PipelinedEnqueue<'a, R>, DataError> {
        self.enqueue_write(ctx, entry, &gate, wal, apply_fn)
    }

    /// A state-dependent writer retains the gate through its decision, receipt and apply.
    pub(super) fn commit_serial<R: Send + 'static>(
        &self,
        ctx: &mut RequestCtx,
        entry: &Arc<ObjectEntry>,
        gate: &mut DurableGate,
        payload: &[u8],
        apply: impl FnOnce(&PrimitiveBody) -> R + Send + 'static,
    ) -> Result<R, DataError> {
        if !self.log.is_replicated() {
            self.commit_wal_bytes(ctx, payload)?;
            return Ok(entry.pending_applies.apply(|| apply(&entry.body)));
        }
        let target = Arc::clone(entry);
        let pending = self.enqueue_write(
            ctx,
            entry,
            gate,
            PipelinedWalPayload {
                prefix: &[],
                payload,
            },
            move || apply(&target.body),
        )?;
        // An unconditional pipelined add must recheck its bounds after a parked set.
        gate.serial_pending = true;
        let result = self.finish_pipelined_commit(ctx, entry, pending);
        gate.serial_pending = entry.pending_applies.pending_count() != 0;
        result
    }

    fn enqueue_write<'a, R: Send + 'static>(
        &'a self,
        ctx: &mut RequestCtx,
        entry: &'a ObjectEntry,
        gate: &DurableGate,
        wal: PipelinedWalPayload<'_>,
        apply_fn: impl FnOnce() -> R + Send + 'static,
    ) -> Result<PipelinedEnqueue<'a, R>, DataError> {
        self.ensure_object_logged(ctx, entry)?;

        if self.log.is_replicated() {
            // Insert the apply slot BEFORE submitting to Raft so no linearizable ReadIndex can
            // finish after commit without seeing this write in `pending_applies`.
            let result_cell = Arc::new((AtomicBool::new(false), Mutex::new(None)));
            let cell_writer = Arc::clone(&result_cell);
            let order_key = entry.pending_applies.enqueue(
                0,
                gate.generation,
                Box::new(move || {
                    let res = apply_fn();
                    *cell_writer.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                    cell_writer.0.store(true, Ordering::Release);
                }),
            )?;
            let mut reservation = ApplyReservation {
                service: self,
                queue: Cow::Borrowed(&entry.pending_applies),
                order_key,
                submitted: None,
                armed: true,
            };
            let expected_term = self.expected_entry_term(ctx, entry);
            let pre_applied = (!self.log.has_state_snapshot())
                .then(|| *self.applied_index.lock().unwrap_or_else(|e| e.into_inner()));
            let submit_res = self.order_job_write(ctx.job_caller, || {
                if wal.prefix.is_empty() {
                    self.log
                        .append_enqueue_for_term(wal.payload, expected_term, gate.dependency)
                } else {
                    self.log.append_enqueue_prefixed_for_term(
                        wal.prefix,
                        wal.payload,
                        expected_term,
                        gate.dependency,
                    )
                }
            });
            // The log's own answer: a refusal is definite and a timeout is not, with or
            // without a barrier.
            let (index, sync_tok) = submit_res.inspect_err(|err| {
                ctx.confirmed = true;
                if err.outcome_unknown() {
                    ctx.proposed = true;
                    self.invalidate_replicated_serving_state(pre_applied);
                }
            })?;
            ctx.proposed = true;
            // A log that committed inside the enqueue reports the index here and none from
            // the wait.
            if sync_tok == 0 && index > 0 {
                self.set_applied_index(index);
            }
            reservation.submitted = Some(sync_tok);
            // No later submission can take the gate yet. Final shutdown may have removed
            // this slot while the adapter was submitting it.
            let mut queue = entry
                .pending_applies
                .inner
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = queue.slots.back_mut() {
                slot.sync_tok = sync_tok;
            } else {
                reservation.armed = false;
                ctx.confirmed = true;
                self.log.forget_unresolved(sync_tok);
                return Err(DataError::Timeout(
                    "service stopped during submission".into(),
                ));
            }
            drop(queue);
            return Ok(PipelinedEnqueue::Pending {
                reservation,
                sync_tok,
                result_cell,
            });
        }

        // Local WAL path:
        // - If `sync_tok == 0` (`WalBuffered`, `InMemory`, or already-synced log), apply directly
        //   under `gate` with zero heap allocation and zero `pending_applies` traffic.
        // - If `sync_tok > 0` (`WalFdatasyncGroupCommit`), enqueue into `pending_applies` and
        //   release `gate` before waiting on `fdatasync`.
        let (_, sync_tok) = self.order_job_write(ctx.job_caller, || {
            if wal.prefix.is_empty() {
                self.log.append_enqueue(wal.payload)
            } else {
                self.log.append_enqueue_prefixed(wal.prefix, wal.payload)
            }
        })?;
        if sync_tok == 0 && entry.pending_applies.pending_count() == 0 {
            return Ok(PipelinedEnqueue::Immediate(
                entry.pending_applies.apply(apply_fn),
            ));
        }
        let result_cell = Arc::new((AtomicBool::new(false), Mutex::new(None)));
        let cell_writer = Arc::clone(&result_cell);
        let order_key = entry.pending_applies.enqueue(
            sync_tok,
            0,
            Box::new(move || {
                let res = apply_fn();
                *cell_writer.1.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                cell_writer.0.store(true, Ordering::Release);
            }),
        )?;
        Ok(PipelinedEnqueue::Pending {
            reservation: ApplyReservation {
                service: self,
                queue: Cow::Borrowed(&entry.pending_applies),
                order_key,
                submitted: Some(sync_tok),
                armed: true,
            },
            sync_tok,
            result_cell,
        })
    }

    /// Wait for the enqueued commit outside `durable_gate`, then drain `pending_applies` in
    /// exact submission order and return the apply result.
    pub(super) fn finish_pipelined_commit<R>(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
        enqueued: PipelinedEnqueue<'_, R>,
    ) -> Result<R, DataError> {
        let (mut reservation, sync_tok, result_cell) = match enqueued {
            PipelinedEnqueue::Immediate(res) => return Ok(res),
            PipelinedEnqueue::Pending {
                reservation,
                sync_tok,
                result_cell,
            } => (reservation, sync_tok, result_cell),
        };

        let order_key = reservation.order_key;
        ctx.confirmed = true;
        let receipt = self.timed_commit(ctx, |_| self.log.wait_synced_index(sync_tok));
        reservation.armed = false;
        match receipt {
            Ok(raft_idx) => {
                if self.log.is_replicated() && raft_idx > 0 {
                    self.set_applied_index(raft_idx);
                }
                #[cfg(test)]
                if let Some(capture) = parked_export::BEFORE_ADD.take() {
                    capture();
                }
                if !result_cell.0.load(Ordering::Acquire) {
                    let drained = if let Some(synced_tok) = self.log.synced_token() {
                        entry
                            .pending_applies
                            .drain_synced(order_key, synced_tok.max(sync_tok))
                    } else {
                        false
                    };
                    if !drained && !result_cell.0.load(Ordering::Acquire) {
                        entry.pending_applies.finish_and_drain(order_key, true);
                    }
                }
                let out = result_cell
                    .1
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                    .ok_or_else(|| {
                        DataError::Timeout("service stopped before applying receipt".into())
                    })?;
                Ok(out)
            }
            Err(err) => {
                if matches!(err, DataError::NotLeader { .. }) {
                    // Set before the slot leaves the queue: an empty queue has no flag to come.
                    entry.pending_applies.refused.store(true, Ordering::Release);
                }
                if self.log.is_unresolved(sync_tok) {
                    reservation.park(sync_tok);
                } else {
                    entry
                        .pending_applies
                        .mark_and_drain_nonblocking(order_key, false);
                }
                Err(err)
            }
        }
    }

    /// Serialize per-object `WAL_CMD_CREATE_OBJECT` persistence via `entry.wal_create_mu` so no
    /// concurrent thread can ever observe `logged == true` before `WAL_CMD_CREATE_OBJECT` has
    /// actually been committed to WAL + quorum.
    pub(super) fn ensure_object_logged(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
    ) -> Result<(), DataError> {
        if entry.logged_in_wal_fast.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut logged = entry
            .wal_create_mu
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *logged {
            return Ok(());
        }
        match entry.retirement() {
            Some(Retirement::Deleted | Retirement::Unconfirmed) => {
                return Err(DataError::NotFound(format!(
                    "object {} was deleted",
                    entry.meta.object_id
                )));
            }
            Some(Retirement::Resynced) => {
                return Err(self.leadership_error("object state was replaced by a resync"));
            }
            Some(Retirement::DeleteUnconfirmed) => {
                return Err(DataError::Timeout(format!(
                    "deletion of object {} was not confirmed",
                    entry.meta.object_id
                )));
            }
            None => {}
        }
        let (read_token, write_token) = match &entry.body {
            PrimitiveBody::Future(f) => f.tokens(),
            PrimitiveBody::Dict(d) => (u128::from(d.epoch()), 0),
            _ => (0, 0),
        };
        let mut w = BinWriter::with_capacity(128);
        encode_wal_create_object(
            &mut w,
            entry.meta.object_id,
            &entry.create_params,
            read_token,
            write_token,
            entry.meta.standalone_expires_at_ms,
        );
        self.commit_wal_bytes(ctx, w.as_slice())
            .inspect_err(|err| {
                if matches!(err, DataError::Timeout(_)) {
                    entry.create_append_timed_out.store(true, Ordering::Release);
                }
            })?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_CREATE_COMMIT.take() {
            hook();
        }
        *logged = true;
        entry.logged_in_wal_fast.store(true, Ordering::Release);
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_CREATE_MARKED.take() {
            hook();
        }
        Ok(())
    }
}
