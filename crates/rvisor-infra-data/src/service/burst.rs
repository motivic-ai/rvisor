use super::*;

/// Complete buffered request frame eligible for pipelined durable-burst coalescing in
/// `DataServer::handle_connection`.
pub(crate) struct BufferedBurstFrame {
    pub hdr: FrameHeader,
    pub payload: Vec<u8>,
}

pub(super) enum BurstOpAction {
    CounterAdd {
        delta: i64,
        payload: Vec<u8>,
    },
    DictPut {
        pairs: Vec<(Vec<u8>, StoredValue)>,
        now_ms: u64,
    },
    DictDelete {
        keys: Vec<Vec<u8>>,
        now_ms: u64,
    },
    RingAppend {
        stored: Vec<StoredValue>,
    },
    QueuePut {
        max_wait_ms: u64,
        stored: Vec<StoredValue>,
    },
}

pub(super) struct PreparedBurstItem {
    pub(super) slot_idx: usize,
    pub(super) entry: Arc<ObjectEntry>,
    pub(super) action: BurstOpAction,
}

pub(super) type BurstOutputSlots = Mutex<Vec<Option<Result<Vec<u8>, DataError>>>>;
pub(super) type SharedBurstOutputs = Arc<BurstOutputSlots>;
pub(super) type StoredBatchWithWire = (
    Result<Vec<StoredValue>, DataError>,
    Vec<u8>,
    Option<Arc<Vec<u8>>>,
);

pub(super) struct PendingBurstDrain<'a> {
    reservation: ApplyReservation<'a>,
    sync_tok: u64,
    applied: Arc<AtomicBool>,
    slots: Vec<usize>,
}

enum BurstPrepareResult {
    Pipelineable(PreparedBurstItem),
    /// Frame requires synchronous single-frame execution after flushing prior enqueued ops
    /// (e.g. bounded counter, remote-global proxy, non-durable op, empty no-op batch, or a
    /// catalog lookup error behind pending work).
    FallbackSync(BufferedBurstFrame),
    /// Frame failed pure validation/lookup before touching any object state.
    ImmediateErr(FrameHeader, DataError),
}

impl DataService {
    // -----------------------------------------------------------------------
    // Pipelined Durable-Burst Coalescing (Local WAL Group-Commit Fast Path)
    // -----------------------------------------------------------------------

    /// Fast-path predicate deciding whether a complete buffered frame is eligible for
    /// pipelined durable-burst coalescing (single `wait_synced` across all buffered mutations).
    pub(crate) fn is_durable_burst_candidate(
        &self,
        opcode: Opcode,
        flags: u16,
        payload: &[u8],
    ) -> bool {
        if self.log.is_replicated()
            || self.shutdown.load(Ordering::Relaxed)
            || (flags & (FLAG_CANCEL | FLAG_GRANT)) != 0
        {
            return false;
        }
        if !matches!(
            opcode,
            Opcode::CounterAdd
                | Opcode::DictPut
                | Opcode::DictDelete
                | Opcode::RingAppend
                | Opcode::QueuePut
        ) {
            return false;
        }
        if (flags & FLAG_DURABLE) != 0 {
            return true;
        }
        if !self.any_durable_default.load(Ordering::Relaxed) || payload.len() < 8 {
            return false;
        }
        let object_id = u64::from_le_bytes(payload[0..8].try_into().unwrap());
        let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
        cat.by_id
            .get(&object_id)
            .is_some_and(|entry| entry.meta.durable_default)
    }

    /// Execute a burst of consecutive complete buffered durable frames sharing a single
    /// `wait_synced` barrier per pipeline wave while strictly preserving B3 (WAL poison),
    /// B4 (WAL-before-mutate + exact WAL-index apply order), and exact per-frame stream order.
    pub(crate) fn dispatch_durable_burst(
        &self,
        conn_id: u64,
        caller: Caller<'_>,
        frames: &mut Vec<BufferedBurstFrame>,
        out_results: &mut Vec<(FrameHeader, Result<Vec<u8>, DataError>)>,
    ) {
        out_results.clear();
        let n = frames.len();
        if n == 0 {
            return;
        }
        if !self.serving_ready.load(Ordering::Acquire) {
            for frame in frames.drain(..) {
                out_results.push((frame.hdr, Err(self.not_serving_error())));
            }
            return;
        }
        if self.shutdown.load(Ordering::Relaxed) {
            for frame in frames.drain(..) {
                out_results.push((
                    frame.hdr,
                    Err(DataError::Draining("server is shutting down".into())),
                ));
            }
            return;
        }

        let headers: Vec<FrameHeader> = frames.iter().map(|f| f.hdr).collect();
        let shared_outputs: SharedBurstOutputs = Arc::new(Mutex::new(vec![None; n]));
        let mut pending_run: Vec<PreparedBurstItem> = Vec::with_capacity(n);
        let mut pending_drains: Vec<PendingBurstDrain<'_>> = Vec::new();
        let mut max_sync_tok = 0u64;
        let mut sync_resp_writer = BinWriter::with_capacity(1024);

        let mut dispatch_sync = |slot_idx: usize, payload| {
            let hdr = headers[slot_idx];
            let (res, _) = self.dispatch_frame_for_caller(
                conn_id,
                caller,
                hdr.opcode,
                hdr.flags,
                hdr.stream_id,
                payload,
                &mut sync_resp_writer,
            );
            let outcome = res.map(|()| sync_resp_writer.as_slice().to_vec());
            shared_outputs.lock().unwrap_or_else(|e| e.into_inner())[slot_idx] = Some(outcome);
        };
        let mut ctx = RequestCtx::for_caller(caller);
        for (slot_idx, frame) in frames.drain(..).enumerate() {
            let has_pending = !pending_run.is_empty() || !pending_drains.is_empty();
            let prepared = self.prepare_burst_frame(&ctx, caller, slot_idx, frame, has_pending);
            if pending_run.first().is_some_and(|first| match &prepared {
                BurstPrepareResult::Pipelineable(item) => {
                    first.entry.meta.object_id != item.entry.meta.object_id
                }
                BurstPrepareResult::FallbackSync(_) => true,
                BurstPrepareResult::ImmediateErr(..) => false,
            }) {
                self.enqueue_same_object_burst_run(
                    &mut ctx,
                    std::mem::take(&mut pending_run),
                    &shared_outputs,
                    &mut pending_drains,
                    &mut max_sync_tok,
                    &mut dispatch_sync,
                );
            }
            match prepared {
                BurstPrepareResult::Pipelineable(item) => pending_run.push(item),
                BurstPrepareResult::ImmediateErr(_hdr, err) => {
                    shared_outputs.lock().unwrap_or_else(|e| e.into_inner())[slot_idx] =
                        Some(Err(err));
                }
                BurstPrepareResult::FallbackSync(frame) => {
                    self.commit_burst_drains(
                        &mut pending_drains,
                        &mut max_sync_tok,
                        &shared_outputs,
                    );
                    dispatch_sync(slot_idx, frame.payload);
                }
            }
        }

        self.enqueue_same_object_burst_run(
            &mut ctx,
            pending_run,
            &shared_outputs,
            &mut pending_drains,
            &mut max_sync_tok,
            &mut dispatch_sync,
        );
        self.commit_burst_drains(&mut pending_drains, &mut max_sync_tok, &shared_outputs);

        let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
        out_results.reserve(n);
        for (hdr, slot) in headers.into_iter().zip(outs.iter_mut()) {
            let res = slot.take().unwrap_or_else(|| {
                Err(DataError::Timeout(
                    "durable burst did not finish applying".into(),
                ))
            });
            out_results.push((hdr, res));
        }
    }

    fn prepare_burst_frame(
        &self,
        ctx: &RequestCtx,
        caller: Caller<'_>,
        slot_idx: usize,
        frame: BufferedBurstFrame,
        has_pending: bool,
    ) -> BurstPrepareResult {
        let durable_flag = (frame.hdr.flags & FLAG_DURABLE) != 0;
        match frame.hdr.opcode {
            Opcode::CounterAdd => {
                let parsed = (|| -> Result<(u64, i64), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let delta = r.read_i64()?;
                    r.finish()?;
                    Ok((oid, delta))
                })();
                let (object_id, delta) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    ctx,
                    caller,
                    object_id,
                    ObjectKind::Counter,
                    Opcode::CounterAdd,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let PrimitiveBody::Counter(counter) = &entry.body else {
                    unreachable!()
                };
                // A synchronous add finishes before the next frame looks up its object.
                if !counter.is_safe_to_pipeline_add(delta) {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::CounterAdd {
                        delta,
                        payload: frame.payload,
                    },
                })
            }
            Opcode::DictPut => {
                type RawDictPut = (u64, Vec<(Vec<u8>, Vec<u8>)>);
                let parsed = (|| -> Result<RawDictPut, DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(8)?;
                    let mut raw_pairs = Vec::with_capacity(count);
                    for _ in 0..count {
                        let k = r.read_bytes_slice()?;
                        let v = r.read_bytes_slice()?;
                        if k.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
                            || v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
                        {
                            return Err(DataError::InvalidArgument(format!(
                                "DictPut entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                            )));
                        }
                        raw_pairs.push((k.to_vec(), v.to_vec()));
                    }
                    r.finish()?;
                    Ok((oid, raw_pairs))
                })();
                let (object_id, raw_pairs) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    ctx,
                    caller,
                    object_id,
                    ObjectKind::Dict,
                    Opcode::DictPut,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || raw_pairs.is_empty()
                {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let mut pairs = Vec::with_capacity(raw_pairs.len());
                for (k, v) in raw_pairs {
                    match self.spiller.store_owned(v) {
                        Ok(sv) => pairs.push((k, sv)),
                        Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                    }
                }
                let now_ms = self.clock.now_unix_ms();
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::DictPut { pairs, now_ms },
                })
            }
            Opcode::DictDelete => {
                let parsed = (|| -> Result<(u64, Vec<Vec<u8>>), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(4)?;
                    let mut keys = Vec::with_capacity(count);
                    for _ in 0..count {
                        keys.push(r.read_bytes_vec()?);
                    }
                    r.finish()?;
                    Ok((oid, keys))
                })();
                let (object_id, keys) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    ctx,
                    caller,
                    object_id,
                    ObjectKind::Dict,
                    Opcode::DictDelete,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || keys.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let now_ms = self.clock.now_unix_ms();
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::DictDelete { keys, now_ms },
                })
            }
            Opcode::RingAppend => {
                let parsed = (|| -> Result<(u64, Vec<(u32, u32)>), DataError> {
                    let mut r = BinReader::new(&frame.payload);
                    let oid = r.read_u64()?;
                    let count = r.read_checked_count(4)?;
                    let mut spans = Vec::with_capacity(count);
                    for _ in 0..count {
                        spans.push(r.read_bytes_span()?);
                    }
                    r.finish()?;
                    Ok((oid, spans))
                })();
                let (object_id, spans) = match parsed {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    ctx,
                    caller,
                    object_id,
                    ObjectKind::Ring,
                    Opcode::RingAppend,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || spans.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let (stored_res, _recycled) = self.store_batch_spans(frame.payload, &spans);
                let stored = match stored_res {
                    Ok(s) => s,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::RingAppend { stored },
                })
            }
            Opcode::QueuePut => {
                let ParsedQueuePut {
                    object_id,
                    max_wait_ms,
                    spans,
                } = match parse_queue_put_payload(&frame.payload) {
                    Ok(p) => p,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let entry = match self.lookup_object_kind(
                    ctx,
                    caller,
                    object_id,
                    ObjectKind::Queue,
                    Opcode::QueuePut,
                ) {
                    Ok(e) => e,
                    Err(_) if has_pending => return BurstPrepareResult::FallbackSync(frame),
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                let durable = durable_flag || entry.meta.durable_default;
                if !durable || entry.is_remote_global(&self.cfg.region_name) || spans.is_empty() {
                    return BurstPrepareResult::FallbackSync(frame);
                }
                let (stored_res, _recycled) = self.store_batch_spans(frame.payload, &spans);
                let stored = match stored_res {
                    Ok(s) => s,
                    Err(err) => return BurstPrepareResult::ImmediateErr(frame.hdr, err),
                };
                BurstPrepareResult::Pipelineable(PreparedBurstItem {
                    slot_idx,
                    entry,
                    action: BurstOpAction::QueuePut {
                        max_wait_ms,
                        stored,
                    },
                })
            }
            _ => BurstPrepareResult::FallbackSync(frame),
        }
    }

    fn burst_gate<'e>(
        &self,
        ctx: &RequestCtx,
        entry: &'e ObjectEntry,
        pending_drains: &mut Vec<PendingBurstDrain<'_>>,
        max_sync_tok: &mut u64,
        outputs: &SharedBurstOutputs,
    ) -> Result<MutexGuard<'e, DurableGate>, DataError> {
        self.durable_gate_with(ctx, entry, || {
            if !pending_drains.is_empty() {
                match self.timed_gate_wait(|| entry.durable_gate.try_lock()) {
                    Ok(gate) => return gate,
                    Err(std::sync::TryLockError::Poisoned(e)) => return e.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        // Even distinct gates can form a cycle through another burst's slots.
                        self.commit_burst_drains(pending_drains, max_sync_tok, outputs);
                        #[cfg(test)]
                        if let Some(hook) = self.before_blocking_burst_gate.get() {
                            hook(entry.meta.object_id);
                        }
                    }
                }
            }
            self.lock_gate(entry)
        })
    }

    pub(super) fn enqueue_same_object_burst_run<'a>(
        &'a self,
        ctx: &mut RequestCtx,
        run: Vec<PreparedBurstItem>,
        shared_outputs: &SharedBurstOutputs,
        pending_drains: &mut Vec<PendingBurstDrain<'a>>,
        max_sync_tok: &mut u64,
        dispatch_sync: &mut impl FnMut(usize, Vec<u8>),
    ) {
        if run.is_empty() {
            return;
        }
        let entry = Arc::clone(&run[0].entry);
        let object_id = entry.meta.object_id;
        #[cfg(test)]
        if let Some(hook) = self.before_burst_or_add_gate.get() {
            hook(object_id, !pending_drains.is_empty());
        }
        let inline = self.inline_wal_values();

        enum ApplyTask {
            CounterAdd {
                slot_idx: usize,
                delta: i64,
            },
            DictPut {
                slot_idx: usize,
                pairs: Vec<(Vec<u8>, StoredValue)>,
                now_ms: u64,
            },
            DictDelete {
                slot_idx: usize,
                keys: Vec<Vec<u8>>,
                now_ms: u64,
            },
            RingAppend {
                slot_idx: usize,
                stored: Vec<StoredValue>,
            },
            QueuePut {
                slot_idx: usize,
                first_seq: u64,
                expire_at_ms: u64,
                stored: Vec<StoredValue>,
            },
            QueueExpire {
                guard: OwnedExpireFlushGuard,
            },
        }

        let slot_indices: Vec<_> = run.iter().map(|item| item.slot_idx).collect();
        let mut acquire_gate = |ctx: &RequestCtx| match self.burst_gate(
            ctx,
            &entry,
            pending_drains,
            max_sync_tok,
            shared_outputs,
        ) {
            Ok(gate) => Some(gate),
            Err(err) => {
                let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                for &idx in &slot_indices {
                    outs[idx] = Some(Err(err.clone()));
                }
                None
            }
        };
        // Queues reserve sequence numbers during encoding. Dicts and rings encode outside the gate.
        let mut maybe_gate = None;
        if matches!(
            entry.body,
            PrimitiveBody::Counter(_) | PrimitiveBody::Queue(_)
        ) {
            let Some(gate) = acquire_gate(ctx) else {
                return;
            };
            // All deltas met the cap. At 64 frames per slot and at most 65536 slots
            // including this one, their combined magnitude is at most 2^58.
            if let PrimitiveBody::Counter(counter) = &entry.body
                && !counter
                    .is_safe_to_pipeline_add_with_pending(0, entry.pending_applies.pending_count())
            {
                drop(gate);
                self.commit_burst_drains(pending_drains, max_sync_tok, shared_outputs);
                for item in run {
                    let BurstOpAction::CounterAdd { payload, .. } = item.action else {
                        unreachable!()
                    };
                    dispatch_sync(item.slot_idx, payload);
                }
                return;
            }
            maybe_gate = Some(gate);
        }
        let mut wal_payloads = Vec::with_capacity(if entry.meta.kind == ObjectKind::Counter {
            1
        } else {
            run.len()
        });
        let mut slot_record_indices: Vec<(usize, usize)> = Vec::with_capacity(run.len());
        let mut apply_tasks = Vec::with_capacity(run.len());
        let mut pending_counter_delta: Option<i64> = None;
        let flush_counter_delta = |pending: &mut Option<i64>, out: &mut Vec<Vec<u8>>| {
            if let Some(d) = pending.take() {
                out.push(encode_counter_add_wal(object_id, d));
            }
        };

        for item in run {
            match item.action {
                BurstOpAction::CounterAdd { delta, .. } => {
                    apply_tasks.push(ApplyTask::CounterAdd {
                        slot_idx: item.slot_idx,
                        delta,
                    });
                    // Regional counters keep separate positive and negative totals, so only
                    // same-sign deltas may share one WAL record.
                    match pending_counter_delta {
                        None => pending_counter_delta = Some(delta),
                        Some(acc) => {
                            let same_sign = (acc < 0) == (delta < 0);
                            if let Some(sum) = acc.checked_add(delta).filter(|_| same_sign) {
                                pending_counter_delta = Some(sum);
                            } else {
                                flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
                                pending_counter_delta = Some(delta);
                            }
                        }
                    }
                    slot_record_indices.push((item.slot_idx, wal_payloads.len()));
                    continue;
                }
                other => {
                    flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
                    let encode_res: Result<(Vec<u8>, ApplyTask), DataError> = match other {
                        BurstOpAction::CounterAdd { .. } => unreachable!(),
                        BurstOpAction::DictPut { pairs, now_ms } => {
                            let mut w = BinWriter::with_capacity(32 + pairs.len() * 32);
                            w.write_u8(WAL_CMD_DICT_PUT);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(pairs.len() as u32);
                            let mut enc_err = None;
                            for (k, v) in &pairs {
                                w.write_bytes(k);
                                if let Err(e) = self.spiller.encode_wal_value(v, inline, &mut w) {
                                    enc_err = Some(e);
                                    break;
                                }
                            }
                            match enc_err {
                                Some(e) => Err(e),
                                None => Ok((
                                    w.into_vec(),
                                    ApplyTask::DictPut {
                                        slot_idx: item.slot_idx,
                                        pairs,
                                        now_ms,
                                    },
                                )),
                            }
                        }
                        BurstOpAction::DictDelete { keys, now_ms } => {
                            let mut w = BinWriter::with_capacity(24 + keys.len() * 16);
                            w.write_u8(WAL_CMD_DICT_DELETE);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(keys.len() as u32);
                            for k in &keys {
                                w.write_bytes(k);
                            }
                            Ok((
                                w.into_vec(),
                                ApplyTask::DictDelete {
                                    slot_idx: item.slot_idx,
                                    keys,
                                    now_ms,
                                },
                            ))
                        }
                        BurstOpAction::RingAppend { stored } => {
                            let mut w = BinWriter::with_capacity(32 + stored.len() * 32);
                            w.write_u8(WAL_CMD_RING_APPEND);
                            w.write_u64(object_id);
                            w.write_u32(stored.len() as u32);
                            let mut enc_err = None;
                            for v in &stored {
                                if let Err(e) = self.spiller.encode_wal_value(v, inline, &mut w) {
                                    enc_err = Some(e);
                                    break;
                                }
                            }
                            match enc_err {
                                Some(e) => Err(e),
                                None => Ok((
                                    w.into_vec(),
                                    ApplyTask::RingAppend {
                                        slot_idx: item.slot_idx,
                                        stored,
                                    },
                                )),
                            }
                        }
                        BurstOpAction::QueuePut {
                            max_wait_ms,
                            stored,
                        } => {
                            let PrimitiveBody::Queue(ref queue) = entry.body else {
                                unreachable!();
                            };
                            match queue.try_reserve_put(
                                stored.len() as u64,
                                max_wait_ms,
                                self.clock.now_unix_ms(),
                            ) {
                                Err(e) => Err(e),
                                Ok((first_seq, expire_at_ms)) => {
                                    let mut w = BinWriter::with_capacity(48 + stored.len() * 32);
                                    w.write_u8(WAL_CMD_QUEUE_PUT_V2);
                                    w.write_u64(object_id);
                                    w.write_u64(first_seq);
                                    w.write_u64(expire_at_ms);
                                    w.write_u32(stored.len() as u32);
                                    let mut enc_err = None;
                                    for v in &stored {
                                        if let Err(e) =
                                            self.spiller.encode_wal_value(v, inline, &mut w)
                                        {
                                            enc_err = Some(e);
                                            break;
                                        }
                                    }
                                    match enc_err {
                                        Some(e) => Err(e),
                                        None => Ok((
                                            w.into_vec(),
                                            ApplyTask::QueuePut {
                                                slot_idx: item.slot_idx,
                                                first_seq,
                                                expire_at_ms,
                                                stored,
                                            },
                                        )),
                                    }
                                }
                            }
                        }
                    };
                    match encode_res {
                        Ok((wal_rec, task)) => {
                            let rec_idx = wal_payloads.len();
                            wal_payloads.push(wal_rec);
                            apply_tasks.push(task);
                            slot_record_indices.push((item.slot_idx, rec_idx));
                        }
                        Err(err) => {
                            drop(maybe_gate);
                            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                            for sidx in slot_indices {
                                outs[sidx] = Some(Err(err.clone()));
                            }
                            return;
                        }
                    }
                }
            }
        }
        flush_counter_delta(&mut pending_counter_delta, &mut wal_payloads);
        if let PrimitiveBody::Queue(ref queue) = entry.body {
            let last = wal_payloads
                .last_mut()
                .expect("a queue burst contains a put");
            let expire_seqs =
                queue.try_claim_pending_expired_seqs(piggyback_expiry_limit(last.len()), &[]);
            if !expire_seqs.is_empty() {
                *last = queue_wal_with_expiry(std::mem::take(last), &expire_seqs);
                apply_tasks.push(ApplyTask::QueueExpire {
                    guard: OwnedExpireFlushGuard::new(Arc::clone(&entry), expire_seqs),
                });
            }
        }

        let Some(_gate) = maybe_gate.or_else(|| acquire_gate(ctx)) else {
            return;
        };
        if let Err(err) = self.ensure_object_logged(ctx, &entry) {
            drop(_gate);
            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
            for slot_idx in slot_indices {
                outs[slot_idx] = Some(Err(err.clone()));
            }
            return;
        }

        let clock = Arc::clone(&self.clock);
        let reaper = Arc::clone(&self.reaper);
        let entry_arc = Arc::clone(&entry);
        let run_apply = move |entry_ref: &ObjectEntry,
                              tasks: Vec<ApplyTask>,
                              outputs: &BurstOutputSlots| {
            let mut results = Vec::with_capacity(tasks.len());
            let mut enc = BinWriter::with_capacity(32);
            for task in tasks {
                enc.clear();
                match task {
                    ApplyTask::CounterAdd { slot_idx, delta } => {
                        let PrimitiveBody::Counter(ref counter) = entry_ref.body else {
                            unreachable!();
                        };
                        let r = counter.add(delta).map(|val| {
                            enc.write_i64(val);
                            enc.as_slice().to_vec()
                        });
                        results.push((
                            slot_idx,
                            r.map_err(|err| entry_ref.logged_counter_error(false, err)),
                        ));
                    }
                    ApplyTask::DictPut {
                        slot_idx,
                        pairs,
                        now_ms,
                    } => {
                        let PrimitiveBody::Dict(ref dict) = entry_ref.body else {
                            unreachable!();
                        };
                        let (version, written) = dict.put_batch(pairs, now_ms);
                        if dict.has_expiring_entries() {
                            reaper.register_local(&entry_arc);
                        }
                        enc.write_u64(version);
                        enc.write_u32(written);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::DictDelete {
                        slot_idx,
                        keys,
                        now_ms,
                    } => {
                        let PrimitiveBody::Dict(ref dict) = entry_ref.body else {
                            unreachable!();
                        };
                        let (deleted, version) = dict.delete_batch(&keys, now_ms);
                        enc.write_u32(deleted);
                        enc.write_u64(version);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::RingAppend { slot_idx, stored } => {
                        let PrimitiveBody::Ring(ref ring) = entry_ref.body else {
                            unreachable!();
                        };
                        let resp = ring.append_batch(stored);
                        enc.write_u64(resp.first_seq);
                        enc.write_u64(resp.last_seq);
                        enc.write_u64(resp.tail_seq);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::QueuePut {
                        slot_idx,
                        first_seq,
                        expire_at_ms,
                        stored,
                    } => {
                        let PrimitiveBody::Queue(ref queue) = entry_ref.body else {
                            unreachable!();
                        };
                        let had_items = !stored.is_empty();
                        let resp =
                            queue.commit_put_batch(first_seq, expire_at_ms, stored, clock.as_ref());
                        if expire_at_ms > 0 && had_items {
                            reaper.register_leader(&entry_arc);
                        }
                        enc.write_u64(resp.first_seq);
                        enc.write_u64(resp.last_seq);
                        enc.write_u64(resp.backlog);
                        results.push((slot_idx, Ok(enc.as_slice().to_vec())));
                    }
                    ApplyTask::QueueExpire { guard } => {
                        guard.commit();
                    }
                }
            }
            let mut outs = outputs.lock().unwrap_or_else(|e| e.into_inner());
            for (slot_idx, res) in results {
                outs[slot_idx] = Some(res);
            }
        };

        let enqueue_res = if wal_payloads.len() == 1 {
            self.log
                .append_enqueue(&wal_payloads[0])
                .map_err(crate::log::BatchEnqueueError::all)
        } else {
            self.log
                .append_batch_enqueue(&wal_payloads)
                .map(|(indices, tok)| (*indices.last().expect("non-empty burst run"), tok))
        };

        match enqueue_res {
            Ok((_last_wal_idx, sync_tok)) => {
                if sync_tok == 0 && entry.pending_applies.pending_count() == 0 {
                    entry
                        .pending_applies
                        .apply(|| run_apply(&entry, apply_tasks, shared_outputs));
                    drop(_gate);
                    return;
                }
                *max_sync_tok = (*max_sync_tok).max(sync_tok);
                let entry_clone = Arc::clone(&entry);
                let outputs_clone = Arc::clone(shared_outputs);
                let applied = Arc::new(AtomicBool::new(false));
                let applied_writer = Arc::clone(&applied);
                let order_key = entry.pending_applies.enqueue(
                    sync_tok,
                    0,
                    Box::new(move || {
                        run_apply(&entry_clone, apply_tasks, &outputs_clone);
                        applied_writer.store(true, Ordering::Release);
                    }),
                );
                let order_key = match order_key {
                    Ok(key) => key,
                    Err(err) => {
                        let mut outputs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                        for index in slot_indices {
                            outputs[index] = Some(Err(err.clone()));
                        }
                        return;
                    }
                };
                let reservation = ApplyReservation {
                    service: self,
                    queue: Cow::Owned(entry.pending_applies.clone()),
                    order_key,
                    submitted: Some(sync_tok),
                    armed: true,
                };
                if sync_tok == 0 {
                    entry
                        .pending_applies
                        .mark_and_drain_nonblocking(order_key, true);
                }
                drop(_gate);
                pending_drains.push(PendingBurstDrain {
                    reservation,
                    sync_tok,
                    applied,
                    slots: slot_indices,
                });
            }
            Err(err) => {
                drop(_gate);
                let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
                for (slot_idx, rec_idx) in slot_record_indices {
                    outs[slot_idx] = Some(Err(err.error_for_record(rec_idx)));
                }
            }
        }
    }

    fn commit_burst_drains(
        &self,
        pending_drains: &mut Vec<PendingBurstDrain<'_>>,
        max_sync_tok: &mut u64,
        shared_outputs: &SharedBurstOutputs,
    ) {
        if pending_drains.is_empty() {
            *max_sync_tok = 0;
            return;
        }
        let sync_res = self.log.wait_synced(*max_sync_tok);
        *max_sync_tok = 0;
        // After a failed sync, runs whose own token was already durable still succeed, and
        // every other run is told the outcome of its own token, not of the newest one.
        let synced_opt = self.log.synced_token();
        let mut failed_slots = Vec::new();
        let mut need_wait = Vec::new();
        for mut drain in pending_drains.drain(..) {
            if drain.applied.load(Ordering::Acquire) {
                drain.reservation.armed = false;
                continue;
            }
            let own_err = match sync_res {
                Err(_) if !synced_opt.is_some_and(|t| t >= drain.sync_tok) => {
                    self.log.wait_synced(drain.sync_tok).err()
                }
                _ => None,
            };
            let reservation = &drain.reservation;
            let done = if let Some(err) = own_err {
                failed_slots.extend(drain.slots.into_iter().map(|slot| (slot, err.clone())));
                reservation
                    .queue
                    .mark_and_drain_nonblocking(reservation.order_key, false)
            } else if let Some(synced_tok) = synced_opt {
                reservation
                    .queue
                    .drain_synced(reservation.order_key, synced_tok.max(drain.sync_tok))
            } else {
                reservation
                    .queue
                    .mark_and_drain_nonblocking(reservation.order_key, true)
            };
            drain.reservation.armed = false;
            if !done && !drain.applied.load(Ordering::Acquire) {
                need_wait.push(drain.reservation);
            }
        }
        for reservation in need_wait {
            reservation.queue.wait_drained(reservation.order_key);
        }
        if !failed_slots.is_empty() {
            let mut outs = shared_outputs.lock().unwrap_or_else(|e| e.into_inner());
            for (slot_idx, err) in failed_slots {
                outs[slot_idx].get_or_insert(Err(err));
            }
        }
    }
}
