use super::*;

struct SessionCloseGuard<'a> {
    pending: &'a AtomicUsize,
    _read: RwLockReadGuard<'a, ()>,
}

impl Drop for SessionCloseGuard<'_> {
    fn drop(&mut self) {
        self.pending.fetch_sub(1, Ordering::Release);
    }
}

impl DataService {
    pub(super) fn record_next_session_id_floor(&self, next: u64) {
        self.min_next_session_id.fetch_max(next, Ordering::AcqRel);
    }

    pub(super) fn handle_open_session(
        &self,
        ctx: &mut RequestCtx,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let ttl_ms = r.read_u64()?;
        let label = r.read_string()?;
        r.finish()?;
        let now_ms = self.clock.now_unix_ms();
        if self.log.is_replicated() {
            let (sid, ttl_ms, exp) = self
                .sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .reserve(ttl_ms, now_ms);
            self.record_next_session_id_floor(sid.saturating_add(1));
            let mut w = BinWriter::with_capacity(32 + label.len());
            w.write_u8(WAL_CMD_SESSION_OPEN);
            w.write_u64(sid);
            w.write_u64(ttl_ms);
            w.write_u64(exp);
            w.write_str(&label);
            self.commit_wal_bytes(ctx, w.as_slice())?;
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(sid, ttl_ms, exp, label);
            out.write_u64(sid);
            out.write_u64(exp);
            return Ok(());
        }

        // Fast path: allocator is within the block already covered by a committed floor record.
        {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if sessions.next_session_id() < sessions.local_id_ceiling() {
                let (sid, exp) = sessions.open(ttl_ms, label, now_ms);
                self.record_next_session_id_floor(sid.saturating_add(1));
                out.write_u64(sid);
                out.write_u64(exp);
                return Ok(());
            }
        }

        // Slow path: reserve the next block of session IDs durably before handing out an ID.
        let _floor_gate = self
            .local_session_floor_gate
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        loop {
            let floor = {
                let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                if sessions.next_session_id() < sessions.local_id_ceiling() {
                    let (sid, exp) = sessions.open(ttl_ms, label, now_ms);
                    self.record_next_session_id_floor(sid.saturating_add(1));
                    out.write_u64(sid);
                    out.write_u64(exp);
                    return Ok(());
                }
                let next = sessions.next_session_id();
                let floor = next.saturating_add(LOCAL_SESSION_ID_FLOOR_STRIDE);
                if floor <= next {
                    return Err(DataError::InternalError(
                        "session ID space exhausted".into(),
                    ));
                }
                floor
            };
            let mut w = BinWriter::with_capacity(9);
            w.write_u8(WAL_CMD_SESSION_ID_FLOOR);
            w.write_u64(floor);
            self.commit_wal_bytes(ctx, w.as_slice())?;
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .raise_local_id_ceiling(floor);
        }
    }

    pub(super) fn handle_session_open_fenced(
        &self,
        ctx: &mut RequestCtx,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let ttl_ms = r.read_u64()?;
        let job_shard_u32 = r.read_u32()?;
        let job_seq = r.read_u64()?;
        let fence = JobFence {
            incarnation: r.read_u64()?,
            epoch: r.read_u64()?,
        };
        r.finish()?;

        let job_shard = u16::try_from(job_shard_u32).map_err(|_| {
            DataError::InvalidArgument(format!("job_shard {job_shard_u32} exceeds u16::MAX"))
        })?;
        let job_id = JobId::new(job_shard, job_seq);

        let _lifecycle = self
            .session_lifecycle_gate
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let _view = self.serving_fences()?;
        let cell = self.fence_cell(job_id);
        let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
        let now_ms = self.clock.now_unix_ms();
        let (sid, eff_ttl_ms, exp, superseded_oids) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(highest) = sessions.highest_fence(job_id)
                && fence < highest
            {
                return Err(DataError::FencingTokenStale(format!(
                    "{job_id} {fence} < active {highest}"
                )));
            }
            let superseded_oids = sessions.superseded_ephemeral_objects(job_id, fence);
            let (sid, eff_ttl_ms, exp) = sessions.reserve(ttl_ms, now_ms);
            (sid, eff_ttl_ms, exp, superseded_oids)
        };
        self.record_next_session_id_floor(sid.saturating_add(1));
        let entries = self.catalog_entries(&superseded_oids);

        // WAL-before-mutate: persist the epoch advance + revocation record before mutating
        // in-memory sessions, ephemeral objects, or LeaseEngine lock state.
        let mut w = BinWriter::with_capacity(64);
        w.write_u8(WAL_CMD_SESSION_OPEN_FENCED);
        w.write_u64(sid);
        w.write_u64(eff_ttl_ms);
        w.write_u64(exp);
        w.write_u16(job_id.shard);
        w.write_u64(job_id.sequence);
        w.write_u64(fence.incarnation);
        w.write_u64(fence.epoch);
        w.write_u64(now_ms);
        let index = match self.commit_wal_bytes(ctx, w.as_slice()) {
            Ok(index) => index,
            Err(err) => {
                if err.outcome_unknown() {
                    for entry in &entries {
                        entry.retire_if_live(Retirement::DeleteUnconfirmed);
                    }
                }
                if matches!(err, DataError::Timeout(_)) {
                    self.mark_fence_unconfirmed(&cell, job_id, fence);
                }
                return Err(err);
            }
        };

        self.apply_session_open_fenced(sid, eff_ttl_ms, exp, (job_id, fence, &cell), index, now_ms);

        out.write_u64(sid);
        out.write_u64(exp);
        Ok(())
    }

    pub(super) fn apply_session_open_fenced(
        &self,
        session_id: u64,
        ttl_ms: u64,
        expires_at_ms: u64,
        (job_id, fence, cell): (JobId, JobFence, &FenceCell),
        raised_at: u64,
        now_ms: u64,
    ) {
        let (revoked, rose) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let revoked = sessions.revoke_superseded_sessions_owned(job_id, fence);
            let rose = sessions.raise_fence(job_id, fence, raised_at);
            sessions.insert_fenced(session_id, ttl_ms, expires_at_ms, job_id, fence);
            (revoked, rose)
        };
        self.record_next_session_id_floor(session_id.saturating_add(1));
        if rose {
            cell.moved();
        }
        self.drop_revoked(revoked, now_ms);
    }

    /// Raises `job_id`'s serving fence locally without marking it committed, after an ambiguous
    /// fence-raise append error (`Timeout`). Any lower placement is refused immediately, while a
    /// retry of the same pair must still commit the raise record before succeeding.
    pub(super) fn mark_fence_unconfirmed(&self, cell: &FenceCell, job_id: JobId, fence: JobFence) {
        let moved = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .raise_fence_unconfirmed(job_id, fence);
        if moved {
            cell.moved();
        }
    }

    /// Raises `job_id`'s fence without opening a session, revoking what a fenced open would.
    pub(super) fn apply_fence_raise(
        &self,
        cell: &FenceCell,
        job_id: JobId,
        fence: JobFence,
        raised_at: u64,
        now_ms: u64,
    ) {
        let (revoked, rose) = {
            let mut sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            let revoked = sessions.revoke_superseded_sessions_owned(job_id, fence);
            (revoked, sessions.raise_fence(job_id, fence, raised_at))
        };
        if rose {
            cell.moved();
        }
        self.drop_revoked(revoked, now_ms);
    }

    fn drop_revoked(&self, revoked: crate::catalog::RevokedSessions, now_ms: u64) {
        let crate::catalog::RevokedSessions {
            ephemeral_oids,
            held_locks,
        } = revoked;
        if !ephemeral_oids.is_empty() {
            let mut removed = Vec::with_capacity(ephemeral_oids.len());
            {
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                for (owner_sid, oid) in ephemeral_oids {
                    if cat
                        .by_id
                        .get(&oid)
                        .is_some_and(|e| e.meta.ephemeral && e.meta.session_id == owner_sid)
                    {
                        let entry = cat.by_id.remove(&oid).unwrap();
                        removed.push(entry);
                    }
                }
            }
            for e in &removed {
                self.reaper.retire(e);
                e.retire_deleted();
                e.close_and_wake();
            }
        }
        self.release_session_locks(held_locks, now_ms);
    }

    fn release_session_locks(&self, held_locks: Vec<(u64, String, u64)>, now_ms: u64) {
        if held_locks.is_empty() {
            return;
        }
        let entries: Vec<(Arc<ObjectEntry>, String, u64)> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            held_locks
                .into_iter()
                .filter_map(|(oid, holder_id, token)| {
                    cat.by_id.get(&oid).cloned().map(|e| (e, holder_id, token))
                })
                .collect()
        };
        for (entry, holder_id, token) in entries {
            if let PrimitiveBody::Lock(ref lock) = entry.body {
                lock.force_release_holder(&holder_id, token, now_ms);
            }
        }
    }

    pub(super) fn handle_heartbeat_session(
        &self,
        ctx: &mut RequestCtx,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;
        let _lifecycle = self
            .session_lifecycle_gate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        let now_ms = self.clock.now_unix_ms();
        let (ttl_ms, exp) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .renewal(session_id, ttl_ms, now_ms)?;
        if self.log.is_replicated() {
            let mut w = BinWriter::with_capacity(32);
            w.write_u8(WAL_CMD_SESSION_HEARTBEAT);
            w.write_u64(session_id);
            w.write_u64(ttl_ms);
            w.write_u64(exp);
            self.commit_wal_bytes(ctx, w.as_slice())?;
        }
        let exp = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .set_expiry(session_id, ttl_ms, exp);
        if exp == 0 {
            return Err(DataError::NotFound(format!(
                "session {session_id} not found"
            )));
        }
        out.write_u64(exp);
        Ok(())
    }

    pub(super) fn handle_close_session(
        &self,
        ctx: &mut RequestCtx,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let session_id = r.read_u64()?;
        r.finish()?;
        let reaped = self.close_session(ctx, session_id)?;
        out.write_u32(reaped);
        Ok(())
    }

    fn enter_session_close(&self) -> SessionCloseGuard<'_> {
        let read = self
            .session_close_gate
            .read()
            .unwrap_or_else(|e| e.into_inner());
        self.pending_session_closes.fetch_add(1, Ordering::Release);
        SessionCloseGuard {
            pending: &self.pending_session_closes,
            _read: read,
        }
    }

    /// Close `session_id` and delete its ephemeral objects. In Raft mode one replicated
    /// `WAL_CMD_SESSION_CLOSE` covers the objects too.
    pub(super) fn close_session(
        &self,
        ctx: &mut RequestCtx,
        session_id: u64,
    ) -> Result<u32, DataError> {
        self.close_session_inner(ctx, session_id, None)
    }

    /// Expire `session_id` only if it still exists and remains due (`expires_at_ms <= now_ms`)
    /// after acquiring `session_lifecycle_gate.write()`, so a concurrent heartbeat that renewed
    /// the session is never overwritten by a stale reaper tick.
    pub(super) fn expire_session_if_due(
        &self,
        ctx: &mut RequestCtx,
        session_id: u64,
        now_ms: u64,
    ) -> Result<u32, DataError> {
        self.close_session_inner(ctx, session_id, Some(now_ms))
    }

    fn close_session_inner(
        &self,
        ctx: &mut RequestCtx,
        session_id: u64,
        expire_at_ms: Option<u64>,
    ) -> Result<u32, DataError> {
        if self.log.is_replicated() {
            let _lifecycle = self
                .session_lifecycle_gate
                .write()
                .unwrap_or_else(|e| e.into_inner());
            let ephemeral_oids: Vec<u64> = {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let Some(session) = sessions.get(session_id) else {
                    if expire_at_ms.is_none() {
                        ctx.observed = true;
                    }
                    return Ok(0);
                };
                if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                    return Ok(0);
                }
                session.ephemeral_objects.iter().copied().collect()
            };
            let entries = self.catalog_entries(&ephemeral_oids);
            let _close = self.enter_session_close();
            if let Err(err) = self.log_session_close(ctx, session_id) {
                if err.outcome_unknown() {
                    for entry in &entries {
                        entry.retire_if_live(Retirement::DeleteUnconfirmed);
                    }
                }
                return Err(err);
            }
            return Ok(self.remove_session_objects(session_id).len() as u32);
        }

        // For reaper expiry (`expire_at_ms.is_some()`), hold `session_lifecycle_gate.write()`
        // across the expiry re-check and object deletions so a concurrent heartbeat cannot renew
        // the session out from under the reaper. Unconditional `close_session` keeps the loop
        // below so concurrent local closes and object creates don't hold the write gate across
        // individual object `durable_gate` waits.
        let _expiry_lifecycle = expire_at_ms.map(|_| {
            self.session_lifecycle_gate
                .write()
                .unwrap_or_else(|e| e.into_inner())
        });
        let mut reaped = 0;
        let close_error = |removed, err| {
            if removed == 0 {
                err
            } else {
                DataError::Timeout(format!(
                    "session close removed {removed} objects before failing: {err}"
                ))
            }
        };
        loop {
            let ids: Vec<_> = {
                let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let Some(session) = sessions.get(session_id) else {
                    return Ok(reaped);
                };
                if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                    return Ok(reaped);
                }
                session.ephemeral_objects.iter().copied().collect()
            };
            if ids.is_empty() {
                let _close_lifecycle = _expiry_lifecycle.is_none().then(|| {
                    self.session_lifecycle_gate
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                });
                let is_fenced = {
                    let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                    let Some(session) = sessions.get(session_id) else {
                        return Ok(reaped);
                    };
                    if expire_at_ms.is_some_and(|now_ms| session.expires_at_ms > now_ms) {
                        return Ok(reaped);
                    }
                    if !session.ephemeral_objects.is_empty() {
                        continue;
                    }
                    session.fencing.is_some()
                };
                let _close = is_fenced.then(|| self.enter_session_close());
                if is_fenced {
                    self.log_session_close(ctx, session_id)
                        .map_err(|err| close_error(reaped, err))?;
                }
                let (_, locks) = self
                    .sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .close_with_locks(session_id);
                self.release_session_locks(locks, self.clock.now_unix_ms());
                return Ok(reaped);
            }
            for id in ids {
                if let Ok(entry) = self.lookup_object_unchecked(id) {
                    if !entry.meta.ephemeral || entry.meta.session_id != session_id {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_ephemeral(session_id, id);
                        continue;
                    }
                    let removed = self
                        .delete_local_session_object(ctx, &entry)
                        .map_err(|err| close_error(reaped, err))?;
                    reaped += u32::from(removed);
                } else {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(session_id, id);
                }
            }
        }
    }

    pub(super) fn catalog_entries(&self, object_ids: &[u64]) -> Vec<Arc<ObjectEntry>> {
        if object_ids.is_empty() {
            return Vec::new();
        }
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        object_ids
            .iter()
            .filter_map(|oid| cat.by_id.get(oid).cloned())
            .collect()
    }

    pub(super) fn delete_local_session_object(
        &self,
        ctx: &mut RequestCtx,
        entry: &Arc<ObjectEntry>,
    ) -> Result<bool, DataError> {
        let logged = match self.persist_delete_if_logged(ctx, entry) {
            Err(DataError::NotFound(_))
                if matches!(
                    entry.retirement(),
                    Some(Retirement::Deleted | Retirement::Unconfirmed)
                ) =>
            {
                return Ok(false);
            }
            result => result?,
        };
        if !logged {
            ctx.unlogged_effect = true;
        }
        Ok(self.unlink_object(entry))
    }

    fn log_session_close(&self, ctx: &mut RequestCtx, session_id: u64) -> Result<(), DataError> {
        let mut w = BinWriter::with_capacity(16);
        w.write_u8(WAL_CMD_SESSION_CLOSE);
        w.write_u64(session_id);
        self.commit_wal_bytes(ctx, w.as_slice()).map(drop)
    }

    pub(super) fn remove_session_objects(&self, session_id: u64) -> Vec<Arc<ObjectEntry>> {
        let (ephemeral_oids, held_locks) = self
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close_with_locks(session_id);
        let mut removed = Vec::with_capacity(ephemeral_oids.len());
        {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            for oid in ephemeral_oids {
                if cat
                    .by_id
                    .get(&oid)
                    .is_some_and(|e| e.meta.ephemeral && e.meta.session_id == session_id)
                {
                    let entry = cat.by_id.remove(&oid).unwrap();
                    removed.push(entry);
                }
            }
        }
        for e in &removed {
            self.reaper.retire(e);
            e.retire_deleted();
            e.close_and_wake();
        }
        self.release_session_locks(held_locks, self.clock.now_unix_ms());
        removed
    }
}
