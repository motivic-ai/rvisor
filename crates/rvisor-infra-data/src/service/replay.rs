use super::*;

impl DataService {
    // -----------------------------------------------------------------------
    // Deterministic WAL Command Replay (Startup Recovery + Follower Apply)
    // -----------------------------------------------------------------------

    pub(crate) fn apply_wal_command(
        &self,
        bytes: &[u8],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        self.apply_wal_command_at(0, bytes, new_term, replay_mode)
    }

    pub(crate) fn apply_wal_command_at(
        &self,
        index: u64,
        bytes: &[u8],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        let mut r = BinReader::new(bytes);
        let mut cmd = r.read_u8()?;
        let mut expired = Vec::new();
        if cmd == WAL_CMD_QUEUE_WITH_EXPIRY {
            let count = r.read_checked_count(8)?;
            expired.reserve(count);
            for _ in 0..count {
                expired.push(r.read_u64()?);
            }
            cmd = r.read_u8()?;
            if !matches!(cmd, WAL_CMD_QUEUE_PUT_V2 | WAL_CMD_QUEUE_ACK_SEQS) {
                return Err(WalApplyError::Decode(DataError::InvalidFrame(
                    "expected put or removal in queue expiry record".into(),
                )));
            }
        }
        let header = r.clone();
        apply_or_abort(
            || {
                let mut header = header;
                let kind = if matches!(
                    cmd,
                    WAL_CMD_SESSION_OPEN
                        | WAL_CMD_SESSION_CLOSE
                        | WAL_CMD_SESSION_OPEN_FENCED
                        | WAL_CMD_SESSION_HEARTBEAT
                        | WAL_CMD_SESSION_ID_FLOOR
                ) {
                    "session"
                } else {
                    "object"
                };
                format!(
                    "{kind} {} (replaying WAL command {cmd})",
                    header.read_u64().unwrap_or_default()
                )
            },
            || self.apply_wal_body(index, cmd, r, &expired, new_term, replay_mode),
        )
    }

    fn apply_wal_body(
        &self,
        index: u64,
        cmd: u8,
        mut r: BinReader<'_>,
        expired: &[u64],
        new_term: Option<LeaderTerm>,
        replay_mode: SessionReplayMode<'_>,
    ) -> Result<(), WalApplyError> {
        let finish = |r: BinReader<'_>| {
            r.finish()?;
            if let Some(term) = new_term {
                self.on_leader_term_change(term);
            }
            Ok::<(), DataError>(())
        };
        match cmd {
            WAL_CMD_CREATE_OBJECT => {
                let object_id = r.read_u64()?;
                let req = CreateOrOpenReq::decode(&mut r)?;
                let read_token = r.read_u128()?;
                let write_token = r.read_u128()?;
                let standalone_expires_at_ms = if r.remaining() == 0 {
                    None
                } else {
                    Some(r.read_u64()?)
                };
                finish(r)?;
                if object_id >= REMOTE_ALIAS_ID_BASE {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        format!("object ID {object_id} is in reserved remote alias space"),
                    )));
                }
                let Some(next_object_id) = object_id.checked_add(1) else {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        "object ID has no successor".into(),
                    )));
                };

                let body = build_primitive_body(&req, self.cfg.region_id, read_token, write_token)
                    .map_err(WalApplyError::Rejected)?;
                let ephemeral = req.name.is_empty();
                let session_id = if ephemeral { req.session_id } else { 0 };
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                cat.next_object_id = cat.next_object_id.max(next_object_id);
                let replacing_provisional = match cat.by_id.get(&object_id) {
                    Some(existing) if existing.logged_in_wal_fast.load(Ordering::Acquire) => {
                        return Ok(());
                    }
                    Some(_) => true,
                    None => false,
                };
                if session_id != 0
                    && let Err(err) = self
                        .sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .attach_ephemeral(session_id, object_id, 0)
                {
                    match replay_mode {
                        SessionReplayMode::Strict => {
                            return Err(WalApplyError::Rejected(err));
                        }
                        SessionReplayMode::LocalTrackUnattached(unattached) => {
                            unattached.insert(object_id);
                        }
                        SessionReplayMode::LocalCompactedPrefix => {}
                    }
                }
                let evicted_provisional = if replacing_provisional {
                    let prev = cat.by_id.remove(&object_id).expect("checked above");
                    if !prev.meta.ephemeral
                        && cat.get_by_name(&prev.meta.namespace, &prev.meta.name) == Some(object_id)
                    {
                        cat.remove_by_name(&prev.meta.namespace, &prev.meta.name);
                    }
                    if prev.meta.ephemeral
                        && prev.meta.session_id != 0
                        && prev.meta.session_id != session_id
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_ephemeral(prev.meta.session_id, object_id);
                    }
                    self.reaper.retire(&prev);
                    Some(prev)
                } else {
                    None
                };
                let durable_default = req.durable_default || req.kind.always_durable();
                if durable_default {
                    self.any_durable_default.store(true, Ordering::Relaxed);
                }
                let meta = ObjectMeta {
                    object_id,
                    kind: req.kind,
                    reserved_namespace: is_reserved_namespace(&req.namespace),
                    namespace: req.namespace.clone(),
                    name: req.name.clone(),
                    ephemeral,
                    session_id,
                    standalone_expires_at_ms,
                    consistency: req.consistency,
                    durable_default,
                    encrypted: (req.obj_flags & OBJ_FLAG_ENCRYPTED) != 0,
                    home_region: if req.home_region.is_empty() {
                        self.cfg.region_name.clone()
                    } else {
                        req.home_region.clone()
                    },
                    remote_object_id: None,
                };
                let entry = ObjectEntry::registered(
                    &self.apply_queues,
                    meta,
                    req.clone(),
                    true,
                    self.current_entry_term(),
                    body,
                );
                self.reaper.register_standalone(&entry);
                cat.by_id.insert(object_id, entry);
                if !ephemeral {
                    cat.insert_by_name(&req.namespace, req.name, object_id);
                }
                drop(cat);
                if let Some(prev) = evicted_provisional {
                    prev.retire_resynced();
                    prev.close_and_wake();
                }
            }
            WAL_CMD_SESSION_OPEN => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let label = r.read_string()?;
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(session_id, ttl_ms, expires_at_ms, label);
                self.record_next_session_id_floor(session_id.saturating_add(1));
            }
            WAL_CMD_SESSION_HEARTBEAT => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_expiry(session_id, ttl_ms, expires_at_ms);
            }
            WAL_CMD_SESSION_CLOSE => {
                let session_id = r.read_u64()?;
                finish(r)?;
                self.remove_session_objects(session_id);
            }
            WAL_CMD_SESSION_OPEN_FENCED => {
                let session_id = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let expires_at_ms = r.read_u64()?;
                let job_shard = r.read_u16()?;
                let job_seq = r.read_u64()?;
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                let now_ms = r.read_u64()?;
                finish(r)?;
                let cell = self.fence_cell(JobId::new(job_shard, job_seq));
                let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
                self.apply_session_open_fenced(
                    session_id,
                    ttl_ms,
                    expires_at_ms,
                    (JobId::new(job_shard, job_seq), fence, &cell),
                    index,
                    now_ms,
                );
            }
            WAL_CMD_FENCE_RAISE => {
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                let now_ms = r.read_u64()?;
                finish(r)?;
                let cell = self.fence_cell(job_id);
                let _order = cell.order.write().unwrap_or_else(|e| e.into_inner());
                self.apply_fence_raise(&cell, job_id, fence, index, now_ms);
            }
            WAL_CMD_SESSION_ID_FLOOR => {
                let floor = r.read_u64()?;
                if floor == 0 {
                    return Err(WalApplyError::Decode(DataError::InvalidFrame(
                        "session ID floor must be >= 1".into(),
                    )));
                }
                finish(r)?;
                self.sessions
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .raise_next_session_id(floor);
                self.record_next_session_id_floor(floor);
            }
            WAL_CMD_DELETE_OBJECT => {
                let object_id = r.read_u64()?;
                finish(r)?;
                if let SessionReplayMode::LocalTrackUnattached(unattached) = replay_mode {
                    unattached.remove(&object_id);
                }
                let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
                let Some(entry) = cat.by_id.remove(&object_id) else {
                    return Ok(());
                };
                if !entry.meta.ephemeral
                    && cat.get_by_name(&entry.meta.namespace, &entry.meta.name) == Some(object_id)
                {
                    cat.remove_by_name(&entry.meta.namespace, &entry.meta.name);
                } else if entry.meta.ephemeral && entry.meta.session_id != 0 {
                    self.sessions
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .detach_ephemeral(entry.meta.session_id, object_id);
                }
                drop(cat);
                self.reaper.retire(&entry);
                entry.close_and_wake();
                entry.retire_deleted();
            }
            WAL_CMD_RING_APPEND => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    parsed.push(ParsedWalValue::decode(&mut r)?);
                }
                finish(r)?;
                let mut items = Vec::with_capacity(count);
                for val in parsed {
                    items.push(
                        self.spiller
                            .materialize_wal_value(val)
                            .map_err(WalApplyError::Storage)?,
                    );
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Ring(ref ring) = entry.body
                {
                    ring.append_batch(items);
                }
            }
            WAL_CMD_RING_APPEND_INLINE => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(4)?;
                let mut items = Vec::with_capacity(count);
                if count == 0 {
                    finish(r)?;
                } else if count == 1 {
                    let bytes = r.read_bytes_slice()?;
                    finish(r)?;
                    items.push(
                        self.spiller
                            .store_slice(bytes)
                            .map_err(WalApplyError::Storage)?,
                    );
                } else {
                    let threshold = self.spiller.threshold();
                    let mut slices = Vec::with_capacity(count);
                    let mut total_bytes = 0usize;
                    let mut all_inline = true;
                    for _ in 0..count {
                        let bytes = r.read_bytes_slice()?;
                        if bytes.len() > threshold {
                            all_inline = false;
                        }
                        total_bytes = total_bytes.saturating_add(bytes.len());
                        slices.push(bytes);
                    }
                    finish(r)?;
                    if all_inline && total_bytes <= u32::MAX as usize {
                        let mut packed = Vec::with_capacity(total_bytes);
                        let mut spans = Vec::with_capacity(count);
                        for s in slices {
                            let start = packed.len() as u32;
                            packed.extend_from_slice(s);
                            spans.push((start, s.len() as u32));
                        }
                        let arc = Arc::new(packed);
                        for (start, len) in spans {
                            items.push(StoredValue::SharedSlice {
                                buf: Arc::clone(&arc),
                                start,
                                len,
                            });
                        }
                    } else {
                        for s in slices {
                            items.push(
                                self.spiller
                                    .store_slice(s)
                                    .map_err(WalApplyError::Storage)?,
                            );
                        }
                    }
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Ring(ref ring) = entry.body
                {
                    ring.append_batch(items);
                }
            }
            WAL_CMD_QUEUE_PUT_V2 => {
                let object_id = r.read_u64()?;
                let first_seq = r.read_u64()?;
                let expire_at_ms = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    parsed.push(ParsedWalValue::decode(&mut r)?);
                }
                finish(r)?;
                if first_seq.checked_add(count as u64).is_none() {
                    return Err(WalApplyError::Rejected(DataError::InvalidArgument(
                        "queue sequence range overflows".into(),
                    )));
                }
                let mut items = Vec::with_capacity(count);
                for val in parsed {
                    items.push(
                        self.spiller
                            .materialize_wal_value(val)
                            .map_err(WalApplyError::Storage)?,
                    );
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    let had_items = !items.is_empty();
                    q.replay_put_with_expiry(
                        first_seq,
                        expire_at_ms,
                        items,
                        self.clock.now_unix_ms(),
                        expired,
                    );
                    if expire_at_ms > 0 && had_items {
                        self.reaper.register_leader(&entry);
                    }
                }
            }
            WAL_CMD_QUEUE_EXPIRE_SEQS => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(8)?;
                let mut seqs = Vec::with_capacity(count);
                for _ in 0..count {
                    seqs.push(r.read_u64()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.replay_expire_seqs(&seqs);
                    if entry.reaper_registered() && !q.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_QUEUE_ACK_SEQS => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(8)?;
                let mut seqs = Vec::with_capacity(count);
                for _ in 0..count {
                    seqs.push(r.read_u64()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Queue(ref q) = entry.body
                {
                    q.replay_ack_with_expiry(&seqs, expired);
                    if entry.reaper_registered() && !q.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_DICT_PUT => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(9)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    let k = r.read_bytes_slice()?;
                    let v = ParsedWalValue::decode(&mut r)?;
                    parsed.push((k, v));
                }
                finish(r)?;
                let mut pairs = Vec::with_capacity(count);
                for (k, v) in parsed {
                    pairs.push((
                        k.to_vec(),
                        self.spiller
                            .materialize_wal_value(v)
                            .map_err(WalApplyError::Storage)?,
                    ));
                }
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.put_batch(pairs, now_ms);
                    if d.has_expiring_entries() {
                        self.reaper.register_local(&entry);
                    }
                }
            }
            WAL_CMD_DICT_DELETE => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(4)?;
                let mut keys = Vec::with_capacity(count);
                for _ in 0..count {
                    keys.push(r.read_bytes_vec()?);
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.delete_batch(&keys, now_ms);
                }
            }
            WAL_CMD_DICT_SWEEP_EXPIRED => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let max_keys = r.read_u32()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.sweep_expired_batch(now_ms, max_keys);
                }
            }
            WAL_CMD_DICT_CLEAR => {
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.clear(now_ms);
                }
            }
            WAL_CMD_DICT_DEBIT => {
                let (object_id, now_ms, items) = decode_dict_debit_wal(&mut r)?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.debit_batch(&items, now_ms, &self.spiller)
                        .map_err(|e| match e {
                            DataError::InvalidArgument(_) => WalApplyError::Rejected(e),
                            other => WalApplyError::Storage(other),
                        })?;
                    if d.has_expiring_entries() {
                        self.reaper.register_local(&entry);
                    }
                }
            }
            WAL_CMD_DICT_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(25)?;
                let mut deltas = Vec::with_capacity(count);
                for _ in 0..count {
                    let key = r.read_bytes_vec()?;
                    let deleted = r.read_bool_u8("deleted")?;
                    let hlc_ms = r.read_u64()?;
                    let logical = r.read_u32()?;
                    let region_id = r.read_u32()?;
                    let value = r.read_bytes_vec()?;
                    deltas.push(DictDeltaEntry {
                        key,
                        deleted,
                        hlc_ms,
                        logical,
                        region_id,
                        value,
                    });
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.merge_delta(deltas, &self.spiller)
                        .map_err(WalApplyError::Storage)?;
                    if d.has_expiring_entries() {
                        self.reaper.register_local(&entry);
                    }
                }
            }
            WAL_CMD_DICT_TX => {
                enum ParsedDictTxOp<'a> {
                    Put(&'a [u8], ParsedWalValue<'a>),
                    Delete(&'a [u8]),
                }
                let object_id = r.read_u64()?;
                let now_ms = r.read_u64()?;
                let count = r.read_checked_count(5)?;
                let mut parsed = Vec::with_capacity(count);
                for _ in 0..count {
                    let op = r.read_u8()?;
                    let k = r.read_bytes_slice()?;
                    match op {
                        1 => {
                            let v = ParsedWalValue::decode(&mut r)?;
                            parsed.push(ParsedDictTxOp::Put(k, v));
                        }
                        2 => parsed.push(ParsedDictTxOp::Delete(k)),
                        other => {
                            return Err(DataError::InvalidFrame(format!(
                                "invalid WAL_CMD_DICT_TX op {other}"
                            ))
                            .into());
                        }
                    }
                }
                finish(r)?;
                let mut ops = Vec::with_capacity(count);
                for op in parsed {
                    match op {
                        ParsedDictTxOp::Put(k, v) => {
                            let v = self
                                .spiller
                                .materialize_wal_value(v)
                                .map_err(WalApplyError::Storage)?;
                            ops.push(PreparedDictTxWrite::Put(k.to_vec(), v));
                        }
                        ParsedDictTxOp::Delete(k) => {
                            ops.push(PreparedDictTxWrite::Delete(k.to_vec()));
                        }
                    }
                }
                // Apply atomically with a SINGLE version bump!
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Dict(ref d) = entry.body
                {
                    d.apply_prepared_tx(ops, now_ms);
                    if d.has_expiring_entries() {
                        self.reaper.register_local(&entry);
                    }
                }
            }
            WAL_CMD_COUNTER_SET => {
                let object_id = r.read_u64()?;
                let value = r.read_i64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.set(value);
                }
            }
            WAL_CMD_COUNTER_ADD => {
                let object_id = r.read_u64()?;
                let delta = r.read_i64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    let _ = c.add(delta);
                }
            }
            WAL_CMD_COUNTER_MERGE_DELTA => {
                let object_id = r.read_u64()?;
                let count = r.read_checked_count(20)?;
                let mut slots = Vec::with_capacity(count);
                for _ in 0..count {
                    let region_id = r.read_u32()?;
                    let pos = r.read_u64()?;
                    let neg = r.read_u64()?;
                    slots.push(CounterDeltaSlot {
                        region_id,
                        pos,
                        neg,
                    });
                }
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Counter(ref c) = entry.body
                {
                    c.merge_delta(&slots);
                }
            }
            WAL_CMD_LOCK_GRANT => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let mode_raw = r.read_u8()?;
                let mode = LockMode::from_u8(mode_raw).ok_or_else(|| {
                    DataError::InvalidFrame(format!("invalid WAL lock mode {mode_raw}"))
                })?;
                let ttl_ms = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    let holder_session_id = parse_session_holder_id(holder_id);
                    if let Some(sid) = holder_session_id
                        && matches!(replay_mode, SessionReplayMode::Strict)
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .validate_active_session(sid, 0)
                            .map_err(WalApplyError::Rejected)?;
                    }
                    if let Ok(resp) = l.replay_grant(holder_id, mode, ttl_ms, now_ms) {
                        self.reaper.register_leader(&entry);
                        if let Some(sid) = holder_session_id {
                            let _ = self
                                .sessions
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .attach_lock(
                                    sid,
                                    object_id,
                                    holder_id.to_owned(),
                                    resp.fencing_token,
                                );
                        }
                    }
                }
            }
            WAL_CMD_LOCK_RENEW => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let ttl_ms = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                    && l.replay_renew(holder_id, fencing_token, ttl_ms, now_ms)
                        .is_ok()
                {
                    self.reaper.register_leader(&entry);
                }
            }
            WAL_CMD_LOCK_RELEASE => {
                let object_id = r.read_u64()?;
                let holder_id = r.read_str_slice()?;
                let fencing_token = r.read_u64()?;
                let now_ms = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Lock(ref l) = entry.body
                {
                    if let Ok(0) = l.replay_release(holder_id, fencing_token, now_ms)
                        && let Some(sid) = parse_session_holder_id(holder_id)
                    {
                        self.sessions
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .detach_lock(sid, object_id, holder_id);
                    }
                    if entry.reaper_registered() && !l.needs_tick() {
                        self.reaper.unregister_leader_if_idle(&entry);
                    }
                }
            }
            WAL_CMD_FUTURE_RESOLVE => {
                let object_id = r.read_u64()?;
                let resolved_at_ms = r.read_u64()?;
                let is_error = r.read_bool_u8("is_error")?;
                let error_code = r.read_u32()?;
                let parsed = ParsedWalValue::decode(&mut r)?;
                finish(r)?;
                let payload = self
                    .spiller
                    .materialize_wal_value(parsed)
                    .map_err(WalApplyError::Storage)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_resolve(resolved_at_ms, is_error, error_code, payload);
                }
            }
            WAL_CMD_FUTURE_SUBSCRIBE => {
                let object_id = r.read_u64()?;
                let subscriber_id = r.read_string()?;
                let delivery_id = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.replay_subscriber(subscriber_id, delivery_id)
                        .map_err(WalApplyError::Rejected)?;
                }
            }
            WAL_CMD_FUTURE_ACK => {
                let object_id = r.read_u64()?;
                let delivery_id = r.read_u64()?;
                finish(r)?;
                if let Ok(entry) = self.lookup_object_unchecked(object_id)
                    && let PrimitiveBody::Future(ref f) = entry.body
                {
                    f.ack_notification(delivery_id);
                }
            }
            other => {
                return Err(
                    DataError::InvalidFrame(format!("unknown WAL command tag {other}")).into(),
                );
            }
        }
        Ok(())
    }
}
