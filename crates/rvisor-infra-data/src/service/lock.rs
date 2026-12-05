use super::*;

impl DataService {
    // -----------------------------------------------------------------------
    // Lock / RLock / RWLock (0x05xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_lock_acquire(
        &self,
        ctx: &mut RequestCtx,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let mode_raw = r.read_u8()?;
        let mode = LockMode::from_u8(mode_raw)
            .ok_or_else(|| DataError::InvalidArgument(format!("unknown lock mode {mode_raw}")))?;
        let ttl_ms = r.read_u64()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_lock_object(ctx, caller, object_id, Opcode::LockAcquire)?;
        let holder_session_id = parse_session_holder_id(holder_id);
        if entry.meta.reserved_namespace && holder_session_id.is_some() {
            return Err(DataError::InvalidArgument(
                "session-bound lock holders are not permitted in reserved namespaces".into(),
            ));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::LockAcquire, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };

        let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
        let deadline = if clamped_wait == 0 {
            None
        } else {
            Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
        };

        // WAL-before-mutate lock acquisition: hold `session_lifecycle_gate.read()` (for
        // session-bound holders) and `durable_gate` ONLY during session validation + preview +
        // WAL commit + commit_acquire + attach_lock, NEVER while parked waiting for contention
        // to clear!
        // Lock order: `session_lifecycle_gate` -> `entry.durable_gate` -> `self.sessions` / `lock`.
        let resp = loop {
            let _session_gate = holder_session_id.map(|_| {
                self.session_lifecycle_gate
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
            });
            if let Some(sid) = holder_session_id {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .validate_active_session(sid, self.clock.now_unix_ms())?;
            }
            let _gate = self.durable_gate(ctx, &entry)?;
            let _commit_guard = lock.begin_commit_guard();
            match lock.preview_acquire(
                holder_id,
                mode,
                ttl_ms,
                self.clock.now_unix_ms(),
                &self.shutdown,
                cancel_ref,
            ) {
                Ok(plan) => {
                    // Locks ALWAYS commit durably through the WAL + regional quorum BEFORE
                    // mutating in-memory grants or advancing `fencing_token`!
                    self.ensure_object_logged(ctx, &entry)?;
                    let mut w = BinWriter::with_capacity(48 + holder_id.len());
                    w.write_u8(WAL_CMD_LOCK_GRANT);
                    w.write_u64(object_id);
                    w.write_str(holder_id);
                    w.write_u8(plan.mode as u8);
                    w.write_u64(plan.ttl_ms);
                    w.write_u64(plan.now_ms);
                    self.commit_wal_bytes(ctx, w.as_slice())?;
                    let granted = entry.pending_applies.apply(|| {
                        let granted = lock.commit_acquire(holder_id, plan)?;
                        self.reaper.register_leader(&entry);
                        if let Some(sid) = holder_session_id
                            && let Err(err) = self
                                .sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .attach_lock(
                                    sid,
                                    object_id,
                                    holder_id.to_owned(),
                                    granted.fencing_token,
                                )
                        {
                            lock.force_release_holder(
                                holder_id,
                                granted.fencing_token,
                                self.clock.now_unix_ms(),
                            );
                            return Err(err);
                        }
                        Ok(granted)
                    })?;
                    break granted;
                }
                Err(contended @ DataError::LockContended { .. })
                    if deadline.is_some_and(|dl| Instant::now() < dl) =>
                {
                    drop(_commit_guard);
                    drop(_gate);
                    drop(_session_gate);
                    let retry = lock.wait_until_retryable(
                        holder_id,
                        mode,
                        deadline.unwrap(),
                        contended,
                        self.clock.as_ref(),
                        &self.shutdown,
                        cancel_ref,
                    );
                    self.recheck_grant(caller)?;
                    retry?;
                }
                Err(err) => return Err(err),
            }
        };

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        Ok(())
    }

    pub(super) fn handle_lock_release(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(ctx, caller, object_id, Opcode::LockRelease)?;
        let holder_session_id = parse_session_holder_id(holder_id);
        if entry.meta.reserved_namespace && holder_session_id.is_some() {
            return Err(DataError::InvalidArgument(
                "session-bound lock holders are not permitted in reserved namespaces".into(),
            ));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::LockRelease, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let _session_gate = holder_session_id.map(|_| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(sid) = holder_session_id {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .validate_active_session(sid, self.clock.now_unix_ms())?;
        }
        let _gate = self.durable_gate(ctx, &entry)?;
        let _commit_guard = lock.begin_commit_guard();
        let now_ms = self.clock.now_unix_ms();
        let _ = lock.preview_release(holder_id, fencing_token, now_ms)?;

        self.ensure_object_logged(ctx, &entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RELEASE);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(fencing_token);
        w.write_u64(now_ms);
        self.commit_wal_bytes(ctx, w.as_slice())?;
        let remaining_depth = entry.pending_applies.apply(|| {
            let remaining_depth = lock.commit_release(holder_id, fencing_token, now_ms)?;
            if remaining_depth == 0
                && let Some(sid) = holder_session_id
            {
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .detach_lock(sid, object_id, holder_id);
            }
            Ok::<_, DataError>(remaining_depth)
        })?;

        out.write_u32(remaining_depth);
        Ok(())
    }

    pub(super) fn handle_lock_renew(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        let ttl_ms = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(ctx, caller, object_id, Opcode::LockRenew)?;
        let holder_session_id = parse_session_holder_id(holder_id);
        if entry.meta.reserved_namespace && holder_session_id.is_some() {
            return Err(DataError::InvalidArgument(
                "session-bound lock holders are not permitted in reserved namespaces".into(),
            ));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::LockRenew, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let _session_gate = holder_session_id.map(|_| {
            self.session_lifecycle_gate
                .read()
                .unwrap_or_else(|e| e.into_inner())
        });
        if let Some(sid) = holder_session_id {
            self.sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .validate_active_session(sid, self.clock.now_unix_ms())?;
        }
        let _gate = self.durable_gate(ctx, &entry)?;
        let _commit_guard = lock.begin_commit_guard();
        let plan =
            lock.preview_renew(holder_id, fencing_token, ttl_ms, self.clock.now_unix_ms())?;

        self.ensure_object_logged(ctx, &entry)?;
        let mut w = BinWriter::with_capacity(48 + holder_id.len());
        w.write_u8(WAL_CMD_LOCK_RENEW);
        w.write_u64(object_id);
        w.write_str(holder_id);
        w.write_u64(plan.fencing_token);
        w.write_u64(plan.ttl_ms);
        w.write_u64(plan.now_ms);
        self.commit_wal_bytes(ctx, w.as_slice())?;
        let resp = entry
            .pending_applies
            .apply(|| lock.commit_renew(holder_id, plan))?;

        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        Ok(())
    }

    pub(super) fn handle_lock_check(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let holder_id = r.read_str_slice()?;
        let fencing_token = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_lock_object(ctx, caller, object_id, Opcode::LockCheck)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::LockCheck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Lock(ref lock) = entry.body else {
            unreachable!();
        };
        let resp = lock.check(holder_id, fencing_token, self.clock.now_unix_ms())?;
        out.write_u64(resp.fencing_token);
        out.write_u64(resp.expires_at_ms);
        out.write_u32(resp.reentrant_depth);
        out.write_u8(u8::from(resp.recall_pending));
        Ok(())
    }
}
