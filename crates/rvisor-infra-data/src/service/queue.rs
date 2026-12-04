use super::*;

/// Leave excess expirations for a later flush when the primary command nearly fills a record.
pub(super) fn piggyback_expiry_limit(primary_len: usize) -> usize {
    let limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(rvisor_infra_log::raft::MAX_PROPOSAL_BYTES);
    (limit.saturating_sub(primary_len).saturating_sub(5) / 8).min(MAX_QUEUE_EXPIRE_WAL_BATCH)
}

/// One log index covers both the queue mutation and the expirations it claimed.
pub(super) fn queue_wal_with_expiry(primary: Vec<u8>, expired: &[u64]) -> Vec<u8> {
    if expired.is_empty() {
        return primary;
    }
    let mut w = BinWriter::with_capacity(5 + expired.len() * 8 + primary.len());
    w.write_u8(WAL_CMD_QUEUE_WITH_EXPIRY);
    w.write_u32(expired.len() as u32);
    for &seq in expired {
        w.write_u64(seq);
    }
    w.write_raw(&primary);
    w.into_vec()
}

/// Maximum expired sequence numbers written in a single `WAL_CMD_QUEUE_EXPIRE_SEQS` record.
pub(super) const MAX_QUEUE_EXPIRE_WAL_BATCH: usize = 4096;

pub(super) struct ParsedQueuePut {
    pub(super) object_id: u64,
    pub(super) max_wait_ms: u64,
    pub(super) spans: Vec<(u32, u32)>,
}

pub(super) fn parse_queue_put_payload(payload: &[u8]) -> Result<ParsedQueuePut, DataError> {
    let mut r = BinReader::new(payload);
    let object_id = r.read_u64()?;
    let max_wait_ms = r.read_u64()?;
    let count = r.read_checked_count(4)?;
    let mut spans = Vec::with_capacity(count);
    for _ in 0..count {
        spans.push(r.read_bytes_span()?);
    }
    r.finish()?;
    Ok(ParsedQueuePut {
        object_id,
        max_wait_ms,
        spans,
    })
}

pub(super) fn encode_queue_expire_seqs_wal(object_id: u64, seqs: &[u64]) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(13 + seqs.len() * 8);
    w.write_u8(WAL_CMD_QUEUE_EXPIRE_SEQS);
    w.write_u64(object_id);
    w.write_u32(seqs.len() as u32);
    for &s in seqs {
        w.write_u64(s);
    }
    w.into_vec()
}

impl DataService {
    // -----------------------------------------------------------------------
    // Queue (0x02xx)
    // -----------------------------------------------------------------------

    pub(super) fn handle_queue_put_owned(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        let ParsedQueuePut {
            object_id,
            max_wait_ms,
            spans,
        } = match parse_queue_put_payload(&payload) {
            Ok(p) => p,
            Err(err) => return (Err(err), payload),
        };

        let entry = match self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Queue,
            Opcode::QueuePut,
        ) {
            Ok(e) => e,
            Err(err) => return (Err(err), payload),
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let res = self
                .forward_object_op(ctx, &entry, Opcode::QueuePut, flags, &payload)
                .map(|resp| out.write_raw(&resp));
            return (res, payload);
        }

        let (stored_res, recycled) = self.store_batch_spans(payload, &spans);
        let stored = match stored_res {
            Ok(s) => s,
            Err(err) => return (Err(err), recycled),
        };

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable && !stored.is_empty() {
            let enqueued = {
                let gate = match self.durable_gate(ctx, &entry) {
                    Ok(gate) => gate,
                    Err(err) => return (Err(err), recycled),
                };
                if let Err(err) = self.ensure_object_logged(ctx, &entry) {
                    return (Err(err), recycled);
                }
                let (first_seq, expire_at_ms) = match queue.try_reserve_put(
                    stored.len() as u64,
                    max_wait_ms,
                    self.clock.now_unix_ms(),
                ) {
                    Ok(v) => v,
                    Err(err) => return (Err(err), recycled),
                };
                let inline = self.inline_wal_values();
                let est_bytes: usize = stored
                    .iter()
                    .map(|v| {
                        if !inline && v.is_spilled() {
                            38
                        } else {
                            5 + v.byte_len()
                        }
                    })
                    .sum();
                let mut w = BinWriter::with_capacity(32 + est_bytes);
                w.write_u8(WAL_CMD_QUEUE_PUT_V2);
                w.write_u64(object_id);
                w.write_u64(first_seq);
                w.write_u64(expire_at_ms);
                w.write_u32(stored.len() as u32);
                for v in &stored {
                    if let Err(err) = self.spiller.encode_wal_value(v, inline, &mut w) {
                        return (Err(err), recycled);
                    }
                }
                let expire_seqs = queue.try_claim_pending_expired_seqs(
                    piggyback_expiry_limit(w.as_slice().len()),
                    &[],
                );
                let expire_guard = (!expire_seqs.is_empty())
                    .then(|| OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone()));
                let entry_clone = Arc::clone(&entry);
                let clock = Arc::clone(&self.clock);
                let reaper = Arc::clone(&self.reaper);
                let apply_fn = move || {
                    if let Some(eg) = expire_guard {
                        eg.commit();
                    }
                    let PrimitiveBody::Queue(ref q) = entry_clone.body else {
                        unreachable!();
                    };
                    let resp = q.commit_put_batch(first_seq, expire_at_ms, stored, clock.as_ref());
                    if expire_at_ms > 0 {
                        reaper.register_leader(&entry_clone);
                    }
                    resp
                };
                let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                match self.enqueue_pipelined_under_gate(
                    ctx,
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &record,
                    },
                    apply_fn,
                ) {
                    Ok(enq) => enq,
                    Err(err) => return (Err(err), recycled),
                }
            };
            match self.finish_pipelined_commit(ctx, &entry, enqueued) {
                Ok(r) => r,
                Err(err) => return (Err(err), recycled),
            }
        } else {
            if let Err(err) = self.wait_replicated_read_applies(&entry, false) {
                return (Err(err), recycled);
            }
            let had_items = !stored.is_empty();
            let resp = match queue.put_batch_checked(
                self.mutation_check(caller),
                stored,
                max_wait_ms,
                self.clock.as_ref(),
            ) {
                Ok(resp) => resp,
                Err(err) => return (Err(err), recycled),
            };
            // Even an empty put can reap expired waiting messages.
            ctx.unlogged_effect = true;
            ctx.observed = !had_items;
            if max_wait_ms > 0 && had_items {
                self.reaper.register_leader(&entry);
            }
            resp
        };

        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.backlog);
        (Ok(()), recycled)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_queue_get(
        &self,
        ctx: &mut RequestCtx,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
        swept: &mut bool,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let consumer_id = r.read_str_slice()?;
        let max_items = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        let visibility_timeout_ms = r.read_u64()?;
        let auto_ack = r.read_bool_u8("auto_ack")?;
        let max_bytes = if r.remaining() > 0 { r.read_u32()? } else { 0 };
        r.finish()?;
        if max_bytes > 0 && max_bytes < 4 {
            return Err(DataError::InvalidFrame(format!(
                "queue get max_bytes ({max_bytes}) is smaller than the 4-byte response header"
            )));
        }

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Queue, Opcode::QueueGet)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::QueueGet, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };

        let fast_acked = (entry.create_params.obj_flags & OBJ_FLAG_SINGLE_READER) != 0 || auto_ack;
        let durable = durable_flag || entry.meta.durable_default;

        // Durable fast-path / auto-ack: peek & resolve blobs -> commit WAL_CMD_QUEUE_ACK_SEQS
        // (piggybacking any pending WAL_CMD_QUEUE_EXPIRE_SEQS) -> pop from `ready` ONLY AFTER WAL
        // commit succeeds! Drop `durable_gate` before waiting!
        if fast_acked && durable {
            let cancelled = || cancel_ref.is_some_and(|flag| flag.load(Ordering::Acquire));
            let clamped_wait = wait_ms.min(MAX_LONG_POLL_WAIT_MS);
            let deadline = if clamped_wait == 0 {
                None
            } else {
                Instant::now().checked_add(Duration::from_millis(u64::from(clamped_wait)))
            };
            let mut waited_in_flight = false;
            loop {
                let predecessor;
                let maybe_enqueued = {
                    let gate = self.durable_gate(ctx, &entry)?;
                    if cancelled() {
                        return Err(DataError::Cancelled("queue get cancelled".into()));
                    }
                    predecessor = (!waited_in_flight)
                        .then(|| entry.pending_applies.last_order_key())
                        .flatten();
                    out.clear();
                    let fast_pin = queue.peek_fast_path_tracking_sweep(
                        max_items,
                        max_bytes,
                        self.clock.as_ref(),
                        &self.spiller,
                        out,
                        swept,
                    )?;
                    if !fast_pin.is_empty() {
                        let peeked_seqs = fast_pin.seqs();
                        let mut w = BinWriter::with_capacity(16 + peeked_seqs.len() * 8);
                        w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
                        w.write_u64(object_id);
                        w.write_u32(peeked_seqs.len() as u32);
                        for &s in peeked_seqs {
                            w.write_u64(s);
                        }
                        let expire_seqs = queue.try_claim_pending_expired_seqs(
                            piggyback_expiry_limit(w.as_slice().len()),
                            peeked_seqs,
                        );
                        let expire_guard = (!expire_seqs.is_empty()).then(|| {
                            OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone())
                        });
                        let owned_pin =
                            OwnedFastPathPin::new(Arc::clone(&entry), fast_pin.into_seqs());
                        let apply_fn = move || {
                            if let Some(eg) = expire_guard {
                                eg.commit();
                            }
                            owned_pin.commit();
                        };
                        let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                        let enqueued = self.enqueue_pipelined_under_gate(
                            ctx,
                            &entry,
                            gate,
                            PipelinedWalPayload {
                                prefix: &[],
                                payload: &record,
                            },
                            apply_fn,
                        )?;
                        Some(enqueued)
                    } else {
                        #[cfg(test)]
                        if let Some(apply) = zero_wait::AFTER_EMPTY_PEEK.take() {
                            apply();
                        }
                        None
                    }
                };
                if let Some(enqueued) = maybe_enqueued {
                    self.finish_pipelined_commit(ctx, &entry, enqueued)?;
                    return Ok(());
                }
                if let Some(dl) = deadline
                    && !queue.is_closed()
                    && !self.shutdown.load(Ordering::Relaxed)
                {
                    let ready = queue.wait_for_ready_tracking_sweep(
                        dl,
                        self.clock.as_ref(),
                        &self.shutdown,
                        cancel_ref,
                        swept,
                    );
                    self.recheck_grant(caller)?;
                    if ready? {
                        continue;
                    }
                }
                if let Some(key) = predecessor
                    && deadline.is_none_or(|dl| Instant::now() >= dl)
                {
                    waited_in_flight = true;
                    if deadline.is_none() {
                        entry.pending_applies.wait_in_flight(
                            self.log.is_replicated().then_some(self.log.as_ref()),
                        )?;
                    } else {
                        let settled = entry.pending_applies.wait_until(
                            self,
                            Instant::now() + self.log.proposal_timeout(),
                            |inner| {
                                inner.slots.front().is_none_or(|slot| slot.order_key > key)
                                    || cancelled()
                                    || queue.is_closed()
                            },
                        );
                        if queue.is_closed() || self.is_shutdown() {
                            break;
                        }
                        if cancelled() {
                            return Err(DataError::Cancelled("queue get cancelled".into()));
                        }
                        settled?;
                    }
                    self.recheck_grant(caller)?;
                    continue;
                }
                break;
            }
            ctx.observed = true;
            out.clear();
            out.write_u32(0);
            return Ok(());
        }

        self.wait_replicated_read_applies(&entry, false)?;
        let delivery_ids = queue.get_tracking_sweep_checked(
            self.mutation_check(caller),
            consumer_id,
            max_items,
            max_bytes,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            self.clock.as_ref(),
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
            swept,
        )?;
        if delivery_ids.is_empty() {
            ctx.observed = true;
        } else {
            self.reaper.register_leader(&entry);
        }
        // A delivery from a deposed leader must not hide the message until visibility timeout.
        // Its confirmation also serves as the completion stop check so a stopped member gives the
        // newly hidden messages back rather than answering Timeout.
        if self.log.is_replicated() && !delivery_ids.is_empty() {
            if let Err(err) = self.confirm_local_answer(ctx.admitted_term, &Ok(()), *swept) {
                queue.give_back_refused(&delivery_ids, self.clock.now_unix_ms());
                return Err(err);
            }
            if let Err(stop) = self.log.check_state() {
                queue.give_back_refused(&delivery_ids, self.clock.now_unix_ms());
                ctx.completion_checked = true;
                return Err(if *swept {
                    DataError::Timeout(format!("request may have swept expired entries: {stop}"))
                } else {
                    stop
                });
            }
            ctx.confirmed = true;
            ctx.completion_checked = true;
        }
        Ok(())
    }

    pub(super) fn handle_queue_ack(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Queue, Opcode::QueueAck)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::QueueAck, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let durable = durable_flag || entry.meta.durable_default;
        let acked = if durable {
            let mut deadline = None;
            loop {
                let gate = self.durable_gate(ctx, &entry)?;
                let ack_pin = queue.peek_ack_seqs(&dids, self.clock.as_ref());
                if ack_pin.is_empty() {
                    if !ack_pin.skipped_pinned {
                        ctx.observed = true;
                        break 0;
                    }
                    let deadline = *deadline
                        .get_or_insert_with(|| Instant::now() + self.log.proposal_timeout());
                    drop(gate);
                    entry.pending_applies.wait_until(self, deadline, |inner| {
                        inner.slots.is_empty() || !queue.has_any_pinned_ack(&dids)
                    })?;
                    continue;
                }
                let acked_seqs = ack_pin.seqs();
                let mut w = BinWriter::with_capacity(16 + acked_seqs.len() * 8);
                w.write_u8(WAL_CMD_QUEUE_ACK_SEQS);
                w.write_u64(object_id);
                w.write_u32(acked_seqs.len() as u32);
                for &s in acked_seqs {
                    w.write_u64(s);
                }
                let expire_seqs = queue.try_claim_pending_expired_seqs(
                    piggyback_expiry_limit(w.as_slice().len()),
                    acked_seqs,
                );
                let expire_guard = (!expire_seqs.is_empty())
                    .then(|| OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs.clone()));
                let owned_pin = OwnedAckPin::new(
                    Arc::clone(&entry),
                    Arc::clone(&self.clock),
                    ack_pin.into_dids_and_seqs(),
                );
                let apply_fn = move || {
                    if let Some(eg) = expire_guard {
                        eg.commit();
                    }
                    owned_pin.commit()
                };
                let record = queue_wal_with_expiry(w.into_vec(), &expire_seqs);
                let enqueued = self.enqueue_pipelined_under_gate(
                    ctx,
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &record,
                    },
                    apply_fn,
                )?;
                break self.finish_pipelined_commit(ctx, &entry, enqueued)?;
            }
        } else {
            queue.ack_checked(self.mutation_check(caller), &dids)?.0
        };
        out.write_u32(acked);
        Ok(())
    }

    pub(super) fn handle_queue_nack(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(8)?;
        let mut dids = Vec::with_capacity(count);
        for _ in 0..count {
            dids.push(r.read_u64()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Queue, Opcode::QueueNack)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::QueueNack, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let requeued =
            queue.nack_checked(self.mutation_check(caller), &dids, self.clock.now_unix_ms())?;
        ctx.unlogged_effect = true;
        out.write_u32(requeued);
        Ok(())
    }

    pub(super) fn handle_queue_stats(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Queue,
            Opcode::QueueStats,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::QueueStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let now_ms = self.clock.now_unix_ms();
        let st = if follower_read {
            queue.stats_readonly(now_ms)
        } else {
            queue.stats(now_ms)
        };
        out.write_u64(st.queued);
        out.write_u64(st.in_flight);
        out.write_u64(st.total_enqueued);
        out.write_u64(st.total_acked);
        out.write_u64(st.total_redelivered);
        out.write_u8(u8::from(st.single_reader));
        out.write_opt_u64(st.oldest_queued_age.map(|age| age.as_millis() as u64));
        out.write_u64(st.total_expired);
        Ok(())
    }

    pub(super) fn handle_queue_peek(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let after_seq = r.read_opt_u64()?;
        let limit = r.read_u32()?;
        let preview_bytes = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Queue, Opcode::QueuePeek)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::QueuePeek, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Queue(ref queue) = entry.body else {
            unreachable!();
        };
        let res = queue.peek_into_writer(
            after_seq,
            limit,
            preview_bytes,
            self.clock.now_unix_ms(),
            !follower_read,
            &self.spiller,
            out,
        );
        if !entry.reaper_registered() && queue.has_peek_index() {
            self.reaper.register_leader(&entry);
        }
        res
    }
}
