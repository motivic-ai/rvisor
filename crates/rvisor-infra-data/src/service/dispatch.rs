use super::*;

/// Outcome of [`DataService::try_ring_fetch_or_park`].
pub(crate) enum TryRingFetch {
    Ready,
    Parked,
    FallbackToWorker,
}

impl DataService {
    /// Register a cancellable stream guard scoped to `(conn_id, stream_id)`.
    pub(super) fn register_stream_cancel(
        &self,
        conn_id: u64,
        stream_id: u64,
    ) -> Option<StreamCancelGuard<'_>> {
        if stream_id == 0 {
            return None;
        }
        let flag = Arc::new(AtomicBool::new(false));
        {
            let mut map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            map.insert((conn_id, stream_id), Arc::clone(&flag));
        }
        Some(StreamCancelGuard {
            svc: self,
            conn_id,
            stream_id,
            flag,
        })
    }

    /// Cancel an in-flight `(conn_id, target_stream_id)`, waking blocked waiters promptly.
    pub fn cancel_stream_for_conn(&self, conn_id: u64, target_stream_id: u64) -> bool {
        let found = {
            let map = self
                .inflight_streams
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(flag) = map.get(&(conn_id, target_stream_id)) {
                flag.store(true, Ordering::SeqCst);
                true
            } else {
                false
            }
        };
        let mut cancelled_async = 0usize;
        if found {
            let entries: Vec<Arc<ObjectEntry>> = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id.values().cloned().collect()
            };
            for e in entries {
                e.wake_waiters();
                if let PrimitiveBody::Ring(r) = &e.body {
                    cancelled_async +=
                        r.cancel_async_waiters_for_conn(conn_id, Some(target_stream_id));
                }
            }
        } else {
            let entries: Vec<Arc<ObjectEntry>> = {
                let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
                cat.by_id.values().cloned().collect()
            };
            for e in entries {
                if let PrimitiveBody::Ring(r) = &e.body {
                    cancelled_async +=
                        r.cancel_async_waiters_for_conn(conn_id, Some(target_stream_id));
                }
            }
        }
        found || cancelled_async > 0
    }

    /// Cancel all direct-parked async ring waiters belonging to `conn_id` (e.g. on disconnect).
    pub(crate) fn cancel_async_waiters_for_conn(&self, conn_id: u64) {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        for e in entries {
            if let PrimitiveBody::Ring(r) = &e.body {
                r.cancel_async_waiters_for_conn(conn_id, None);
            }
        }
    }

    /// Non-blocking `RingFetch` fast path for `RvrpServer`:
    /// - Returns `Ok(Ok(TryRingFetch::Ready))` if encoded directly into `out`.
    /// - Returns `Ok(Ok(TryRingFetch::Parked))` if registered directly on the `RingObject`.
    /// - Returns `Ok(Ok(TryRingFetch::FallbackToWorker))` if this request requires remote
    ///   forwarding or replicated `ReadIndex` (so the caller should park on `ConnWorker`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn try_ring_fetch_or_park<F, E>(
        &self,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
        make_waiter: F,
    ) -> Result<Result<TryRingFetch, DataError>, E>
    where
        F: FnOnce(
            String,
            u64,
            u64,
            usize,
            usize,
            Instant,
            BlobSpiller,
        ) -> Result<AsyncRingWaiter, E>,
    {
        if !self.serving_ready.load(Ordering::Acquire) {
            return Ok(Err(self.not_serving_error()));
        }
        // Opening the serving service has already initialized the node's shared stop handle.
        // A stopped fetch goes through dispatch so a handoff can run on the connection worker.
        if self.log.is_replicated()
            && ((flags & FLAG_STALE_OK) == 0 || self.log.check_state().is_err())
        {
            return Ok(Ok(TryRingFetch::FallbackToWorker));
        }
        let mut r = BinReader::new(payload);
        let (object_id, reader_id, from_seq, max_items, max_bytes, wait_ms) = match (|| {
            let object_id = r.read_u64()?;
            let reader_id = r.read_str_slice()?;
            let from_seq = r.read_u64()?;
            let max_items = r.read_u32()?;
            let max_bytes = r.read_u32()?;
            let wait_ms = r.read_u32()?;
            r.finish()?;
            Ok::<_, DataError>((
                object_id, reader_id, from_seq, max_items, max_bytes, wait_ms,
            ))
        })() {
            Ok(v) => v,
            Err(e) => return Ok(Err(e)),
        };

        let ctx = RequestCtx::for_caller(caller);
        let entry = match self.lookup_object_kind(
            &ctx,
            caller,
            object_id,
            ObjectKind::Ring,
            Opcode::RingFetch,
        ) {
            Ok(e) => e,
            Err(e) => return Ok(Err(e)),
        };
        if !reader_id.is_empty()
            && let Err(e) =
                authorize_reserved_write(caller, entry.meta.reserved_namespace, Opcode::RingFetch)
        {
            return Ok(Err(e));
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            return Ok(Ok(TryRingFetch::FallbackToWorker));
        }

        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        out.clear();
        let spiller = self.spiller.clone();
        match ring.try_fetch_or_register_waiter(
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            out,
            |start_seq, item_limit, byte_budget, deadline| {
                make_waiter(
                    reader_id.to_owned(),
                    from_seq,
                    start_seq,
                    item_limit,
                    byte_budget,
                    deadline,
                    spiller,
                )
            },
        ) {
            Ok(Ok(true)) => {
                if self.log.is_replicated()
                    && let Err(stop) = self.log.check_state()
                {
                    out.clear();
                    return Ok(Err(stop));
                }
                Ok(Ok(TryRingFetch::Ready))
            }
            Ok(Ok(false)) => {
                self.reaper.register_local(&entry);
                Ok(Ok(TryRingFetch::Parked))
            }
            Ok(Err(e)) => Ok(Err(e)),
            Err(e) => Err(e),
        }
    }

    /// Cancellable streams currently registered under `stream_id`, across all connections.
    pub fn inflight_streams_with_id(&self, stream_id: u64) -> usize {
        self.inflight_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .keys()
            .filter(|&&(_, sid)| sid == stream_id)
            .count()
    }

    #[cfg(test)]
    pub(crate) fn queue_counts_for_test(&self, object_id: u64) -> (u64, u64) {
        let entry = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.get(&object_id).cloned().expect("queue exists")
        };
        let PrimitiveBody::Queue(ref q) = entry.body else {
            panic!("object {object_id} is not a queue");
        };
        let st = q.stats(self.clock.now_unix_ms());
        (st.queued, st.in_flight)
    }

    /// Cancel an in-flight stream on default connection `0` (for direct `dispatch_frame` callers).
    pub fn cancel_stream(&self, target_stream_id: u64) -> bool {
        self.cancel_stream_for_conn(0, target_stream_id)
    }

    /// Primary wire request dispatcher (default `conn_id = 0` for direct in-process callers).
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    pub fn dispatch_frame(
        &self,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        self.dispatch_frame_for_conn(0, opcode, flags, stream_id, req_payload, out)
    }

    /// Connection-scoped wire request dispatcher isolating `inflight_streams` by `(conn_id, stream_id)`.
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    pub fn dispatch_frame_for_conn(
        &self,
        conn_id: u64,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        self.dispatch_frame_for_caller(
            conn_id,
            Caller::None,
            opcode,
            flags,
            stream_id,
            req_payload,
            out,
        )
    }

    /// Connection-scoped wire request dispatcher carrying the connection's verified [`Caller`].
    /// Refuses requests on a local log until [`DataService::start_serving`] succeeds.
    #[allow(clippy::too_many_arguments)]
    pub fn dispatch_frame_for_caller(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        if !self.serving_ready.load(Ordering::Acquire) {
            out.clear();
            return (Err(self.not_serving_error()), req_payload);
        }
        let mut ctx = RequestCtx::for_caller(caller);
        #[cfg(test)]
        if opcode == Opcode::CounterAdd
            && let Some(streams) = self.dispatched_add_streams.get()
        {
            streams.lock().unwrap().push(stream_id);
        }
        if !self.log.is_replicated() {
            return self.dispatch_frame_inner(
                &mut ctx,
                conn_id,
                caller,
                opcode,
                flags,
                stream_id,
                req_payload,
                out,
            );
        }
        if !is_replicated_mutating_opcode(opcode) {
            let (res, payload) = self.dispatch_frame_inner(
                &mut ctx,
                conn_id,
                caller,
                opcode,
                flags,
                stream_id,
                req_payload,
                out,
            );
            // A barrier that succeeded in a later term says nothing for a catalog synchronized
            // in an earlier one, whether the read found a value there or found nothing.
            let term = ctx.take_admitted_term();
            if !ctx.forwarded && !self.term_stands(term, &res) {
                out.clear();
                // A refusal says nothing happened, and the cursor has moved.
                let err = if ctx.unlogged_effect {
                    DataError::Timeout(
                        "read admission term no longer stands after a cursor operation".into(),
                    )
                } else {
                    self.leadership_error("read admission term no longer stands")
                };
                return (Err(err), payload);
            }
            // Only requests that assert synchronized data state are refused on a stopped member;
            // member-local/control requests (BlobRoots, Ping, Hello, CancelStream, GrantPresent)
            // answer as before.
            if is_replicated_read_opcode(opcode)
                && let Err(stop) = self.log.check_state()
            {
                out.clear();
                let err = match res {
                    Err(err) if err.outcome_unknown() => err,
                    _ if ctx.unlogged_effect => {
                        DataError::Timeout(format!("request may have taken effect: {stop}"))
                    }
                    _ => stop,
                };
                return (Err(err), payload);
            }
            return (res, payload);
        }

        let (mut res, payload) = self.dispatch_frame_inner(
            &mut ctx,
            conn_id,
            caller,
            opcode,
            flags,
            stream_id,
            req_payload,
            out,
        );
        let term = ctx.take_admitted_term();
        // A forwarded answer came from the object's home region and does not rest on this
        // member's catalog, so do not run a local leadership barrier for it.
        if !ctx.confirmed
            && !ctx.forwarded
            && !matches!(
                res,
                Err(DataError::NotLeader { .. } | DataError::Draining(_))
            )
            && !res.as_ref().is_err_and(DataError::outcome_unknown)
            && let Err(err) = self.confirm_local_answer(
                if res.is_err() || ctx.observed {
                    term
                } else {
                    0
                },
                &res,
                ctx.proposed || ctx.unlogged_effect,
            )
        {
            out.clear();
            res = Err(err);
        }
        if !ctx.completion_checked
            && let Err(stop) = self.log.check_state()
        {
            out.clear();
            let may_have_effect = ctx.proposed || ctx.unlogged_effect;
            let err = match res {
                Err(err) if err.outcome_unknown() => err,
                _ if may_have_effect => {
                    DataError::Timeout(format!("request may have committed: {stop}"))
                }
                _ => stop,
            };
            return (Err(err), payload);
        }
        (res, payload)
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_frame_inner(
        &self,
        ctx: &mut RequestCtx,
        conn_id: u64,
        caller: Caller<'_>,
        opcode: Opcode,
        flags: u16,
        stream_id: u64,
        req_payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        out.clear();
        if self.shutdown.load(Ordering::Relaxed) && opcode != Opcode::Ping {
            return (
                Err(DataError::Draining("server is shutting down".into())),
                req_payload,
            );
        }
        if let Caller::Job(grant) = caller {
            let refused = match grant_rule(opcode) {
                GrantRule::Never => Err(DataError::Unauthorized(format!(
                    "{opcode:?} is not available under a job's grant"
                ))),
                _ => self.check_expiry(grant.grant().job_id, grant.grant().not_after_unix_ms),
            };
            if let Err(err) = refused {
                return (Err(err), req_payload);
            }
        }

        // In Raft mode every mutation is proposed; a leader-local write would be lost on failover.
        let durable_flag = (flags & FLAG_DURABLE) != 0 || self.log.is_replicated();
        let stale_ok = (flags & FLAG_STALE_OK) != 0 && opcode != Opcode::CancelStream;
        let mut follower_read = false;
        if matches!(
            opcode,
            Opcode::ListObjects
                | Opcode::ObjectScan
                | Opcode::OpenObject
                | Opcode::CreateOrOpenObject
        ) {
            ctx.read_started = Some(Instant::now());
        }

        if self.log.is_replicated() {
            if is_replicated_mutating_opcode(opcode) {
                match self
                    .log
                    .check_leader()
                    .and_then(|()| self.ensure_leader_synced())
                {
                    Ok(term) => ctx.admitted_term = term,
                    Err(err) => return (Err(err), req_payload),
                }
            } else if is_replicated_read_opcode(opcode)
                || (opcode == Opcode::CancelStream && matches!(caller, Caller::Job(_)))
            {
                if self.log.is_leader() {
                    // ReadIndex: a deposed leader still believes it leads until check_quorum fires.
                    let synced = self.ensure_leader_synced().and_then(|term| {
                        if stale_ok {
                            Ok(())
                        } else {
                            ctx.admitted_term = term;
                            self.log.linearize_barrier().map(drop)
                        }
                    });
                    if let Err(err) = synced {
                        return (Err(err), req_payload);
                    }
                } else if stale_ok {
                    if let Err(err) = self.sync_from_log_as_follower() {
                        return (Err(err), req_payload);
                    }
                    follower_read = true;
                } else {
                    // Refused even if an election has made this member the leader since it
                    // looked: nothing above synchronized it for that term.
                    let err = self.leadership_error("this member did not lead when the read came");
                    return (Err(err), req_payload);
                }
            }
        }
        // After the resync above, so a member that has just taken over compares with the fence
        // the group committed and not with the one it last applied.
        if let Caller::Job(grant) = caller
            && !matches!(opcode, Opcode::Hello | Opcode::Ping)
            && let Err(err) = self.check_grant_fence(grant)
        {
            return (Err(err), req_payload);
        }

        // Zero-copy fast path for RingAppend and QueuePut (transfers `req_payload` into Arc
        // only when no oversized spilled sibling would pin the request buffer).
        match opcode {
            Opcode::RingAppend => {
                return self.handle_ring_append_owned(
                    ctx,
                    caller,
                    flags,
                    durable_flag,
                    req_payload,
                    out,
                );
            }
            Opcode::QueuePut => {
                return self.handle_queue_put_owned(
                    ctx,
                    caller,
                    flags,
                    durable_flag,
                    req_payload,
                    out,
                );
            }
            _ => {}
        }

        let res = match opcode {
            Opcode::Hello => self.handle_hello(&req_payload, out),
            Opcode::Ping => self.handle_ping(&req_payload, out),
            Opcode::OpenSession => authorize_session_op(caller, Opcode::OpenSession)
                .and_then(|()| self.handle_open_session(ctx, &req_payload, out)),
            Opcode::SessionOpenFenced => authorize_session_op(caller, Opcode::SessionOpenFenced)
                .and_then(|()| self.handle_session_open_fenced(ctx, &req_payload, out)),
            Opcode::HeartbeatSession => authorize_session_op(caller, Opcode::HeartbeatSession)
                .and_then(|()| self.handle_heartbeat_session(ctx, &req_payload, out)),
            Opcode::CloseSession => authorize_session_op(caller, Opcode::CloseSession)
                .and_then(|()| self.handle_close_session(ctx, &req_payload, out)),
            Opcode::CreateOrOpenObject => {
                self.handle_create_or_open(ctx, caller, &req_payload, out)
            }
            Opcode::DeleteObject => self.handle_delete_object(ctx, caller, &req_payload, out),
            Opcode::ListObjects => self.handle_list_objects(ctx, caller, &req_payload, out),
            Opcode::CancelStream => self.handle_cancel_stream(conn_id, &req_payload, out),
            Opcode::BlobRoots => authorize_blob_roots(caller)
                .and_then(|()| self.handle_blob_roots(&req_payload, out)),
            Opcode::OpenObject => self.handle_open_object(ctx, caller, &req_payload, out),
            Opcode::ObjectScan => {
                self.handle_object_scan(ctx, caller, stale_ok, follower_read, &req_payload, out)
            }
            Opcode::GrantPresent | Opcode::GrantPresentForwarded => {
                Err(DataError::InvalidArgument(format!(
                    "{opcode:?} is answered by the connection that receives it"
                )))
            }

            Opcode::RingFetch => {
                self.handle_ring_fetch(ctx, conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::RingSeek => self.handle_ring_seek(ctx, caller, flags, &req_payload, out),
            Opcode::RingStats => self.handle_ring_stats(ctx, caller, flags, &req_payload, out),

            Opcode::QueueGet => {
                let mut swept = false;
                let answer = self.handle_queue_get(
                    ctx,
                    conn_id,
                    caller,
                    flags,
                    durable_flag,
                    stream_id,
                    &req_payload,
                    out,
                    &mut swept,
                );
                if swept {
                    ctx.unlogged_effect = true;
                    match answer {
                        Err(err) if !matches!(err, DataError::Timeout(_)) => {
                            out.clear();
                            Err(DataError::Timeout(format!(
                                "queue get failed after sweeping expired entries: {err}"
                            )))
                        }
                        other => other,
                    }
                } else {
                    answer
                }
            }
            Opcode::QueueAck => {
                self.handle_queue_ack(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::QueueNack => self.handle_queue_nack(ctx, caller, flags, &req_payload, out),
            Opcode::QueueStats => {
                self.handle_queue_stats(ctx, caller, flags, follower_read, &req_payload, out)
            }
            Opcode::QueuePeek => {
                self.handle_queue_peek(ctx, caller, flags, follower_read, &req_payload, out)
            }

            Opcode::DictGet => self.handle_dict_get(
                ctx,
                caller,
                flags,
                stale_ok,
                follower_read,
                &req_payload,
                out,
            ),
            Opcode::DictPut => {
                self.handle_dict_put(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictDelete => {
                self.handle_dict_delete(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictCas => {
                self.handle_dict_cas(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictKeys => self.handle_dict_keys(
                ctx,
                caller,
                flags,
                stale_ok,
                follower_read,
                &req_payload,
                out,
            ),
            Opcode::DictScan => self.handle_dict_scan(
                ctx,
                caller,
                flags,
                stale_ok,
                follower_read,
                &req_payload,
                out,
            ),
            Opcode::DictChanges => self.handle_dict_changes(
                ctx,
                conn_id,
                caller,
                flags,
                stale_ok,
                follower_read,
                stream_id,
                &req_payload,
                out,
            ),
            Opcode::DictTx => {
                self.handle_dict_tx(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictLen => self.handle_dict_len(
                ctx,
                caller,
                flags,
                stale_ok,
                follower_read,
                &req_payload,
                out,
            ),
            Opcode::DictClear => {
                self.handle_dict_clear(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::DictDebit => {
                self.handle_dict_debit(ctx, caller, flags, durable_flag, &req_payload, out)
            }

            Opcode::CounterAdd => {
                self.handle_counter_add(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::CounterGet => {
                self.handle_counter_get(ctx, caller, flags, stale_ok, &req_payload, out)
            }
            Opcode::CounterSet => {
                self.handle_counter_set(ctx, caller, flags, durable_flag, &req_payload, out)
            }
            Opcode::CounterCas => {
                self.handle_counter_cas(ctx, caller, flags, durable_flag, &req_payload, out)
            }

            Opcode::LockAcquire => {
                self.handle_lock_acquire(ctx, conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::LockRelease => self.handle_lock_release(ctx, caller, flags, &req_payload, out),
            Opcode::LockRenew => self.handle_lock_renew(ctx, caller, flags, &req_payload, out),
            Opcode::LockCheck => self.handle_lock_check(ctx, caller, flags, &req_payload, out),

            Opcode::FutureResolve => {
                self.handle_future_resolve(ctx, caller, flags, &req_payload, out)
            }
            Opcode::FutureAwait => {
                self.handle_future_await(ctx, conn_id, caller, flags, stream_id, &req_payload, out)
            }
            Opcode::FutureSubscribe => self.handle_future_subscribe(
                ctx,
                conn_id,
                caller,
                flags,
                stream_id,
                &req_payload,
                out,
            ),
            Opcode::FutureAckNotification => {
                self.handle_future_ack_notification(ctx, caller, flags, &req_payload, out)
            }

            Opcode::SyncDictDelta => self.handle_sync_dict_delta(ctx, caller, &req_payload, out),
            Opcode::SyncCounterDelta => {
                self.handle_sync_counter_delta(ctx, caller, &req_payload, out)
            }

            Opcode::RingAppend | Opcode::QueuePut => unreachable!(),
        };

        (res, req_payload)
    }

    // -----------------------------------------------------------------------
    // Forwarding helper for Global objects whose home_region != local region
    // -----------------------------------------------------------------------

    pub(super) fn check_region_forward(
        ctx: &RequestCtx,
        home_region: &str,
    ) -> Result<(), DataError> {
        if ctx.job_caller.is_some() {
            return Err(DataError::Unauthorized(format!(
                "a grant cannot create a cross-region object (home region '{home_region}')"
            )));
        }
        Ok(())
    }

    pub(super) fn forward_object_op(
        &self,
        ctx: &mut RequestCtx,
        entry: &ObjectEntry,
        opcode: Opcode,
        flags: u16,
        req_payload: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        let remote_id = entry.meta.remote_object_id.ok_or_else(|| {
            DataError::InternalError("missing remote_object_id for global proxy".into())
        })?;
        if req_payload.len() < 8 {
            return Err(DataError::InvalidFrame(
                "payload shorter than object_id".into(),
            ));
        }
        let grant = if ctx.job_caller.is_some() {
            let Some(grant) = ctx
                .forwarded_grant
                .as_ref()
                .filter(|g| !g.raw_bytes.is_empty())
            else {
                return Err(DataError::Unauthorized(
                    "forwarded grant requires signed grant bytes".into(),
                ));
            };
            Some(Arc::clone(grant))
        } else {
            None
        };
        let mut rewritten = req_payload.to_vec();
        rewritten[0..8].copy_from_slice(&remote_id.to_le_bytes());
        ctx.forwarded = true;
        let res = if let Some(ref grant) = grant {
            self.remote_regions.forward_granted(
                &entry.meta.home_region,
                opcode,
                flags,
                &rewritten,
                grant,
            )
        } else {
            self.remote_regions
                .forward_raw(&entry.meta.home_region, opcode, flags, &rewritten)
        };
        if is_replicated_mutating_opcode(opcode)
            && (res.is_ok() || res.as_ref().is_err_and(DataError::outcome_unknown))
        {
            ctx.proposed = true;
        }
        let (_hdr, resp) = res?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Control / Session / Catalog (0x00xx)
    // -----------------------------------------------------------------------

    fn handle_hello(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let min_ver = r.read_u16()?;
        let max_ver = r.read_u16()?;
        let _client_name = r.read_str_slice()?;
        r.finish()?;

        let negotiated = negotiate_data_version(min_ver, max_ver).ok_or_else(|| {
            DataError::InvalidFrame(format!(
                "incompatible RVDT protocol version range [{min_ver}..={max_ver}] (server supports {DATA_PROTO_VERSION})"
            ))
        })?;
        out.write_u16(negotiated);
        out.write_u32(self.cfg.region_id);
        out.write_str(&self.cfg.region_name);
        out.write_u64(self.cfg.server_id);
        out.write_u32(MAX_DATA_FRAME_LEN);
        Ok(())
    }

    fn handle_ping(&self, payload: &[u8], out: &mut BinWriter) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let nonce = r.read_u64()?;
        r.finish()?;
        out.write_u64(nonce);
        out.write_u64(self.clock.now_unix_ms());
        Ok(())
    }

    fn handle_cancel_stream(
        &self,
        conn_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let target_stream_id = r.read_u64()?;
        r.finish()?;
        let cancelled = self.cancel_stream_for_conn(conn_id, target_stream_id);
        out.write_u8(u8::from(cancelled));
        Ok(())
    }
}

pub(super) struct StreamCancelGuard<'a> {
    svc: &'a DataService,
    conn_id: u64,
    stream_id: u64,
    pub(super) flag: Arc<AtomicBool>,
}

impl Drop for StreamCancelGuard<'_> {
    fn drop(&mut self) {
        let mut map = self
            .svc
            .inflight_streams
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        map.remove(&(self.conn_id, self.stream_id));
    }
}

#[inline]
pub(super) const fn is_replicated_mutating_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::OpenSession
            | Opcode::SessionOpenFenced
            | Opcode::HeartbeatSession
            | Opcode::CloseSession
            | Opcode::CreateOrOpenObject
            | Opcode::DeleteObject
            | Opcode::RingAppend
            | Opcode::QueuePut
            | Opcode::QueueGet
            | Opcode::QueueAck
            | Opcode::QueueNack
            | Opcode::DictPut
            | Opcode::DictDelete
            | Opcode::SyncDictDelta
            | Opcode::SyncCounterDelta
            | Opcode::DictCas
            | Opcode::DictTx
            | Opcode::DictClear
            | Opcode::DictDebit
            | Opcode::CounterAdd
            | Opcode::CounterSet
            | Opcode::CounterCas
            | Opcode::LockAcquire
            | Opcode::LockRelease
            | Opcode::LockRenew
            | Opcode::FutureResolve
            | Opcode::FutureSubscribe
            | Opcode::FutureAckNotification
    )
}

#[inline]
pub(super) const fn is_replicated_read_opcode(opcode: Opcode) -> bool {
    matches!(
        opcode,
        Opcode::ListObjects
            | Opcode::OpenObject
            | Opcode::ObjectScan
            | Opcode::RingFetch
            | Opcode::RingSeek
            | Opcode::RingStats
            | Opcode::QueueStats
            | Opcode::QueuePeek
            | Opcode::DictGet
            | Opcode::DictKeys
            | Opcode::DictScan
            | Opcode::DictChanges
            | Opcode::DictLen
            | Opcode::CounterGet
            | Opcode::LockCheck
            | Opcode::FutureAwait
    )
}
