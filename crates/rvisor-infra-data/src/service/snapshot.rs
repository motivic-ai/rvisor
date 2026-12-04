use super::*;

impl DataService {
    /// Trigger automatic Raft log compaction when applied log bytes or entries since the last
    /// snapshot exceed `cfg.raft_compact_bytes` / `cfg.raft_compact_entries`.
    ///
    /// Safe to invoke on both Raft leaders and followers without holding any `DataService` object
    /// or catalog locks. Returns `true` if a compaction succeeded.
    pub fn maybe_compact_raft_log(&self) -> bool {
        if self.cfg.raft_compact_bytes == 0
            || self.cfg.raft_max_snapshot_bytes == 0
            || !self.log.is_replicated()
            || self.is_shutdown()
        {
            return false;
        }
        let Some((applied_index, snapshot_index, applied_bytes)) = self.log.compaction_status()
        else {
            return false;
        };
        if applied_index <= snapshot_index {
            return false;
        }

        let Ok(mut tracker) = self.raft_compaction.try_lock() else {
            return false;
        };

        if snapshot_index > tracker.last_snapshot_index {
            tracker.last_snapshot_index = snapshot_index;
            tracker.bytes_at_last_snapshot = applied_bytes;
            tracker.next_retry_at = None;
        }

        if let Some(retry_at) = tracker.next_retry_at
            && Instant::now() < retry_at
        {
            return false;
        }

        let uncompacted_entries = applied_index.saturating_sub(snapshot_index);
        let uncompacted_bytes = applied_bytes.saturating_sub(tracker.bytes_at_last_snapshot);

        let max_snapshot_bytes = self
            .cfg
            .raft_max_snapshot_bytes
            .min(rvisor_infra_log::raft::MAX_TOTAL_SNAPSHOT_BYTES as u64);
        let effective_compact_bytes = effective_raft_compact_bytes(
            self.cfg.raft_compact_bytes,
            tracker.last_snapshot_bytes,
            max_snapshot_bytes,
        );

        let bytes_exceeded = uncompacted_bytes >= effective_compact_bytes;
        let entries_exceeded = self.cfg.raft_compact_entries > 0
            && uncompacted_entries >= self.cfg.raft_compact_entries;

        if !bytes_exceeded && !entries_exceeded {
            return false;
        }

        let mut target = applied_index.saturating_sub(self.cfg.raft_compact_trailing_entries);
        if target <= snapshot_index {
            if bytes_exceeded {
                target = applied_index;
            } else {
                return false;
            }
        }
        let target = target.min(applied_index);
        if target <= snapshot_index {
            return false;
        }

        // Pre-check estimated snapshot size before invoking `compact_up_to()`: `RaftNode` runs
        // `encode_snapshot()` synchronously on the Raft event loop thread, so calling it when
        // live state exceeds `raft_max_snapshot_bytes` (clamped to `MAX_TOTAL_SNAPSHOT_BYTES`)
        // stalls heartbeats/elections and spikes RSS.
        let est_snapshot_bytes = self.log.estimated_snapshot_bytes();
        let max_snapshot_ceiling = effective_raft_snapshot_ceiling(max_snapshot_bytes);
        if let Some(est) = est_snapshot_bytes
            && est > max_snapshot_ceiling
        {
            tracker.next_retry_at = Some(Instant::now() + RAFT_COMPACT_OVERSIZED_PRECHECK_BACKOFF);
            return false;
        }

        match self.log.compact_up_to(target) {
            Ok(()) => {
                let (new_snap, new_bytes) = self
                    .log
                    .compaction_status()
                    .map_or((target, applied_bytes), |(_, s, b)| (s, b));
                tracker.last_snapshot_index = new_snap.max(target);
                tracker.bytes_at_last_snapshot = applied_bytes.min(new_bytes);
                if let Some(est) = est_snapshot_bytes {
                    tracker.last_snapshot_bytes = est;
                }
                tracker.next_retry_at = None;
                true
            }
            Err(DataError::Draining(_)) => {
                tracker.next_retry_at = Some(Instant::now() + Duration::from_secs(1));
                false
            }
            Err(DataError::InternalError(ref msg))
                if msg.contains("MAX_SNAPSHOT_BYTES")
                    || msg.contains("MAX_TOTAL_SNAPSHOT_BYTES") =>
            {
                tracker.next_retry_at = Some(Instant::now() + RAFT_COMPACT_OVERSIZED_ERR_BACKOFF);
                false
            }
            Err(_) => {
                tracker.next_retry_at = Some(Instant::now() + Duration::from_millis(250));
                false
            }
        }
    }

    // -----------------------------------------------------------------------
    // Deterministic State Snapshot & Restore (Raft Compaction / InstallSnapshot)
    // -----------------------------------------------------------------------

    pub(crate) fn set_applied_index(&self, idx: u64) {
        let advanced = {
            let mut guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
            if idx > *guard {
                *guard = idx;
                true
            } else {
                false
            }
        };
        if advanced
            && self.force_sync_pending.load(Ordering::Acquire)
            && self.log.is_replicated()
            && !self.log.has_state_snapshot()
        {
            let mut st = self.resync_state.lock().unwrap_or_else(|e| e.into_inner());
            if self.force_sync_pending.load(Ordering::Acquire) {
                st.snapshotless_reset_needed = true;
            }
        }
    }

    pub(crate) fn on_leader_term_change(&self, term: LeaderTerm) {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id.values().cloned().collect()
        };
        for entry in entries {
            if let PrimitiveBody::Lock(ref lock) = entry.body {
                lock.on_leader_change(term, 0);
            }
        }
    }

    /// Fast, lock-minimal estimate of the serialized byte size produced by
    /// [`Self::encode_snapshot`], used to pre-size snapshot buffers and skip compaction attempts
    /// that would exceed `DataServiceConfig::raft_max_snapshot_bytes` (clamped to
    /// `rvisor_infra_log::raft::MAX_TOTAL_SNAPSHOT_BYTES`).
    pub fn estimated_snapshot_bytes(&self) -> usize {
        let entries: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| e.logged_in_wal_fast.load(Ordering::Acquire))
                .cloned()
                .collect()
        };
        let mut total = 40usize; // header(36) + crc32c trailer(4)
        for entry in &entries {
            let body_est = match &entry.body {
                PrimitiveBody::Ring(ring) => ring.estimated_snapshot_bytes(),
                PrimitiveBody::Queue(queue) => queue.estimated_snapshot_bytes(),
                PrimitiveBody::Dict(dict) => dict.estimated_snapshot_bytes(),
                PrimitiveBody::Counter(counter) => counter.estimated_snapshot_bytes(),
                PrimitiveBody::Lock(lock) => lock.estimated_snapshot_bytes(),
                PrimitiveBody::Future(fut) => fut.estimated_snapshot_bytes(),
            };
            // object_id(8) + create_params + body_len(4) + body_est + session_id(8) + expires(8)
            total = total
                .saturating_add(28)
                .saturating_add(entry.create_params.encoded_len())
                .saturating_add(body_est);
        }
        {
            let sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            total = total.saturating_add(estimated_sessions_snapshot_bytes(&sessions));
        }
        total
    }

    fn check_snapshot_state(&self) -> Result<(), DataError> {
        match &self.actor_stop {
            Some(stopped) => stopped.get().map_or(Ok(()), |stop| Err(stop.error.clone())),
            None => self.log.check_state(),
        }
    }

    /// Capture a point-in-time frozen snapshot of the full durable catalog, all logged primitive
    /// bodies, and the session table with O(1) `Arc::clone` payload handles.
    ///
    /// The returned [`FrozenDataSnapshot`] is `Send + 'static` and completely detached from
    /// mutable [`DataService`] state, allowing expensive serialization, CRC32C, and disk
    /// persistence to execute off the Raft actor thread without blocking heartbeats or proposals.
    ///
    /// Note: any [`StoredValue::Spilled`] entries remain referenced by `BlobId` and rely on the
    /// backing [`BlobStore`] retaining those blobs until [`FrozenDataSnapshot::encode`] finishes
    /// (guaranteed for `DataRaftStateMachine`'s private non-GC `MemoryStore`).
    pub fn capture_frozen_snapshot(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<FrozenDataSnapshot, DataError> {
        self.check_snapshot_state()?;
        let snap = self.capture_snapshot_state(last_applied_index, last_applied_term)?;
        self.check_snapshot_state()?;
        Ok(snap)
    }

    pub(crate) fn capture_snapshot_state(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<FrozenDataSnapshot, DataError> {
        #[cfg(test)]
        if let Some(pause) = parked_export::BEFORE_CAPTURE_MARK.take() {
            pause();
        }
        let mark = self.apply_queues.snapshot_mark()?;
        let (next_object_id, live_entries): (u64, Vec<Arc<ObjectEntry>>) = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            let list = cat
                .by_id
                .values()
                .filter(|e| e.logged_in_wal_fast.load(Ordering::Acquire))
                .cloned()
                .collect();
            (cat.next_object_id, list)
        };

        let mut estimated_capacity = 40usize; // header(36) + crc32c(4)
        let mut entries = Vec::with_capacity(live_entries.len());
        let mut entry_marks = Vec::with_capacity(live_entries.len());
        for entry in live_entries {
            let Some(entry_mark) = entry.pending_applies.apply_mark() else {
                self.apply_queues.snapshot_mark()?;
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            };
            let (body, body_est) = match &entry.body {
                PrimitiveBody::Ring(ring) => {
                    let frozen = ring.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Ring(frozen), est)
                }
                PrimitiveBody::Queue(queue) => {
                    let frozen = queue.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Queue(frozen), est)
                }
                PrimitiveBody::Dict(dict) => {
                    let frozen = dict.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Dict(frozen), est)
                }
                PrimitiveBody::Counter(counter) => {
                    let frozen = counter.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Counter(frozen), est)
                }
                PrimitiveBody::Lock(lock) => {
                    let frozen = lock.capture_snapshot()?;
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Lock(frozen), est)
                }
                PrimitiveBody::Future(fut) => {
                    let frozen = fut.capture_snapshot();
                    let est = frozen.estimated_bytes();
                    (FrozenPrimitiveBody::Future(frozen), est)
                }
            };
            if entry.pending_applies.apply_mark() != Some(entry_mark) {
                if self.apply_queues.snapshot_mark()? != mark {
                    return Err(DataError::Timeout(
                        "a parked apply or a restore overlapped the snapshot capture".into(),
                    ));
                }
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            }
            estimated_capacity = estimated_capacity
                .saturating_add(28)
                .saturating_add(entry.create_params.encoded_len())
                .saturating_add(body_est);
            entries.push(FrozenObjectEntry {
                object_id: entry.meta.object_id,
                create_params: entry.create_params.clone(),
                body,
                session_id: entry.meta.session_id,
                standalone_expires_at_ms: entry.meta.standalone_expires_at_ms.unwrap_or(0),
            });
            entry_marks.push((entry, entry_mark));
            #[cfg(test)]
            if let Some(pause) = parked_export::AFTER_CAPTURE_ENTRY.take() {
                pause();
            }
        }

        let sessions = {
            let guard = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
            estimated_capacity =
                estimated_capacity.saturating_add(estimated_sessions_snapshot_bytes(&guard));
            let sess_entries = guard.entries();
            let mut frozen_entries = Vec::with_capacity(sess_entries.len());
            let mut fenced_sessions = Vec::new();
            let mut held_locks = Vec::new();
            for s in sess_entries {
                frozen_entries.push(FrozenSessionEntry {
                    session_id: s.session_id,
                    ttl_ms: s.ttl_ms,
                    expires_at_ms: s.expires_at_ms,
                    label: s.label.clone(),
                });
                if let Some((job_id, fence)) = s.fencing {
                    fenced_sessions.push((s.session_id, job_id, fence));
                }
                for ((oid, holder_id), &token) in &s.held_locks {
                    held_locks.push((s.session_id, *oid, token, holder_id.clone()));
                }
            }
            FrozenSessions {
                next_session_id: guard.next_session_id().max(guard.local_id_ceiling()),
                entries: frozen_entries,
                fenced_sessions,
                highest_epochs: guard.highest_fences(),
                held_locks,
            }
        };

        let parked_index = self.apply_queues.parked_index.load(Ordering::Acquire);
        if self.apply_queues.snapshot_mark()? != mark {
            return Err(DataError::Timeout(
                "a parked apply or a restore overlapped the snapshot capture".into(),
            ));
        }
        for (entry, entry_mark) in &entry_marks {
            if entry.pending_applies.apply_mark() != Some(*entry_mark) {
                return Err(DataError::Timeout(
                    "snapshot deferred for an in-flight apply".into(),
                ));
            }
        }
        if last_applied_index < parked_index {
            return Err(DataError::Timeout(
                "snapshot index is behind a late commit in the image".into(),
            ));
        }
        Ok(FrozenDataSnapshot {
            last_applied_index,
            last_applied_term,
            next_object_id,
            entries,
            sessions,
            estimated_capacity,
            spiller: self.spiller.clone(),
        })
    }

    /// Serialize the full durable catalog and all logged primitive bodies into a canonical,
    /// self-contained, CRC32C-verified `RVDS` v4 snapshot suitable for Raft compaction and
    /// `InstallSnapshot` transfer.
    pub fn encode_snapshot(
        &self,
        last_applied_index: u64,
        last_applied_term: LeaderTerm,
    ) -> Result<Vec<u8>, DataError> {
        self.capture_frozen_snapshot(last_applied_index, last_applied_term)?
            .encode()
    }

    /// Replace this service's catalog and primitive state from a snapshot produced by
    /// [`Self::encode_snapshot`], returning `(last_applied_index, last_applied_term)`.
    /// Installing an older snapshot can lower job fences. Use this operator rollback only
    /// on a stopped service. Serving recovery installs the snapshot with its committed tail.
    ///
    /// For a service nothing is writing to (the state machine a Raft member applies into).
    /// It does not settle entries or fence requests: on a service that is taking writes, a
    /// request that holds an entry from before the restore writes into an object the catalog
    /// no longer has.
    pub fn restore_snapshot(&self, bytes: &[u8]) -> Result<(u64, LeaderTerm), DataError> {
        self.check_snapshot_state()?;
        let mut ready = self.fences_ready.write().unwrap_or_else(|e| e.into_inner());
        let mut recovery = self
            .local_recovery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut applied_guard = self.applied_index.lock().unwrap_or_else(|e| e.into_inner());
        let (idx, term) = self.restore_snapshot_unlocked(bytes, recovery.as_mut())?;
        *ready = true;
        *applied_guard = idx;
        Ok((idx, term))
    }

    pub(super) fn restore_snapshot_unlocked(
        &self,
        bytes: &[u8],
        recovery: Option<&mut LocalRecovery>,
    ) -> Result<(u64, LeaderTerm), DataError> {
        if bytes.len() < 40 {
            return Err(DataError::InvalidFrame(format!(
                "data snapshot truncated: {} bytes < 40",
                bytes.len()
            )));
        }
        let (payload, crc_tail) = bytes.split_at(bytes.len() - 4);
        let expected_crc = u32::from_le_bytes(crc_tail.try_into().unwrap());
        let actual_crc = crc32c(payload);
        if actual_crc != expected_crc {
            return Err(DataError::InvalidFrame(format!(
                "data snapshot CRC32C mismatch: expected {expected_crc:#010x}, got {actual_crc:#010x}"
            )));
        }

        let mut r = BinReader::new(payload);
        let magic = [r.read_u8()?, r.read_u8()?, r.read_u8()?, r.read_u8()?];
        if magic != DATA_SNAPSHOT_MAGIC {
            return Err(DataError::InvalidFrame(format!(
                "invalid data snapshot magic: {magic:?}"
            )));
        }
        let version = r.read_u16()?;
        if version != DATA_SNAPSHOT_VERSION {
            return Err(DataError::InvalidFrame(format!(
                "unsupported data snapshot version: {version} (expected {DATA_SNAPSHOT_VERSION})"
            )));
        }
        let reserved = r.read_u16()?;
        if reserved != 0 {
            return Err(DataError::InvalidFrame(
                "non-zero reserved bytes in data snapshot header".into(),
            ));
        }
        let last_applied_index = r.read_u64()?;
        let last_applied_term = LeaderTerm(r.read_u64()?);
        let mut next_object_id = r.read_u64()?;
        if next_object_id > REMOTE_ALIAS_ID_BASE {
            return Err(DataError::InvalidFrame(format!(
                "snapshot next_object_id ({next_object_id}) exceeds local object ID space"
            )));
        }
        let object_count = r.read_checked_count(16)?;

        let mut by_id = HashMap::with_capacity_and_hasher(object_count, FastBuildHasher::new());
        let mut by_name: HashMap<String, BTreeMap<String, u64>, FastBuildHasher> =
            HashMap::with_hasher(FastBuildHasher::new());
        let mut new_leader_reaper: ReaperMap = HashMap::with_hasher(FastBuildHasher::new());
        let mut new_standalone_reaper = BTreeSet::new();
        let mut any_durable_default = false;

        for _ in 0..object_count {
            let object_id = r.read_u64()?;
            if object_id >= REMOTE_ALIAS_ID_BASE {
                return Err(DataError::InvalidFrame(format!(
                    "snapshot object_id ({object_id}) is in reserved remote alias space"
                )));
            }
            let req = CreateOrOpenReq::decode(&mut r)?;
            let body_bytes = r.read_bytes_slice()?;

            if object_id >= next_object_id {
                next_object_id = object_id.saturating_add(1);
            }

            let body = build_primitive_body(&req, self.cfg.region_id, 0, 0)?;
            match &body {
                PrimitiveBody::Ring(ring) => {
                    let mut br = BinReader::new(body_bytes);
                    ring.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Queue(queue) => {
                    let mut br = BinReader::new(body_bytes);
                    queue.restore_snapshot(&self.spiller, &mut br, self.clock.now_unix_ms())?;
                    br.finish()?;
                }
                PrimitiveBody::Dict(dict) => {
                    let mut br = BinReader::new(body_bytes);
                    dict.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Counter(counter) => {
                    let mut br = BinReader::new(body_bytes);
                    counter.restore_snapshot(&mut br)?;
                    br.finish()?;
                }
                PrimitiveBody::Lock(lock) => {
                    lock.restore_snapshot(body_bytes)?;
                }
                PrimitiveBody::Future(fut) => {
                    let mut br = BinReader::new(body_bytes);
                    fut.restore_snapshot(&self.spiller, &mut br)?;
                    br.finish()?;
                }
            }
            let sid = r.read_u64()?;
            let exp = r.read_u64()?;
            let (session_id, standalone_expires_at_ms) = (sid, (exp != 0).then_some(exp));

            let ephemeral = req.name.is_empty();
            let durable_default = req.durable_default || req.kind.always_durable();
            if durable_default {
                any_durable_default = true;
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
            if !ephemeral {
                if let Some(ns_map) = by_name.get_mut(&req.namespace) {
                    ns_map.insert(req.name, object_id);
                } else {
                    let mut ns_map = BTreeMap::new();
                    ns_map.insert(req.name, object_id);
                    by_name.insert(req.namespace, ns_map);
                }
            }
            if let Some(exp) = entry.meta.standalone_expires_at_ms {
                new_standalone_reaper.insert((exp, object_id, entry.reaper_key));
            }
            if entry.needs_leader_tick() {
                entry
                    .reaper_state
                    .store(REAPER_REGISTERED, Ordering::Release);
                new_leader_reaper.insert(entry.reaper_key, Arc::downgrade(&entry));
            }
            by_id.insert(object_id, entry);
        }

        let mut sessions = SessionTable::new();
        sessions.raise_next_session_id(r.read_u64()?);
        let count = r.read_checked_count(28)?;
        for _ in 0..count {
            let session_id = r.read_u64()?;
            let ttl_ms = r.read_u64()?;
            let expires_at_ms = r.read_u64()?;
            let label = r.read_string()?;
            sessions.insert(session_id, ttl_ms, expires_at_ms, label);
        }
        for e in by_id.values().filter(|e| e.meta.session_id != 0) {
            let _ = sessions.attach_ephemeral(e.meta.session_id, e.meta.object_id, 0);
        }
        // Trailing fencing & epoch table (omitted when all three tables are empty).
        if r.remaining() > 0 {
            let fenced_count = r.read_checked_count(34)?;
            for _ in 0..fenced_count {
                let sid = r.read_u64()?;
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                sessions.set_session_fencing(sid, job_id, fence);
            }
            let fence_count = r.read_checked_count(26)?;
            for _ in 0..fence_count {
                let job_id = JobId::new(r.read_u16()?, r.read_u64()?);
                let fence = JobFence {
                    incarnation: r.read_u64()?,
                    epoch: r.read_u64()?,
                };
                sessions.raise_fence(job_id, fence, 0);
            }
            let lock_count = r.read_checked_count(28)?;
            for _ in 0..lock_count {
                let sid = r.read_u64()?;
                let oid = r.read_u64()?;
                let token = r.read_u64()?;
                let holder_id = r.read_string()?;
                let _ = sessions.attach_lock(sid, oid, holder_id, token);
            }
        }
        r.finish()?;
        self.check_snapshot_state()?;

        let cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        let orders: Vec<_> = cells
            .values()
            .map(|cell| cell.order.write().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let old_entries: Vec<Arc<ObjectEntry>> = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            let old: Vec<_> = std::mem::replace(&mut cat.by_id, by_id)
                .into_values()
                .collect();
            cat.by_name = by_name;
            cat.next_object_id = next_object_id.max(1);
            {
                let mut cur_sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let floor = self
                    .min_next_session_id
                    .load(Ordering::Acquire)
                    .max(cur_sessions.next_session_id());
                sessions.raise_next_session_id(floor);
                self.record_next_session_id_floor(sessions.next_session_id());
                *cur_sessions = sessions;
            }
            for cell in cells.values() {
                cell.moved();
            }
            self.reaper
                .replace_all(&old, new_leader_reaper, new_standalone_reaper);
            old
        };
        drop(orders);
        drop(cells);
        self.any_durable_default
            .store(any_durable_default, Ordering::Release);
        for old in old_entries {
            old.close_and_wake();
        }

        if let Some(base) = recovery {
            base.replayed_through = last_applied_index;
            base.unattached.clear();
        }
        self.apply_queues.image_replaced();
        Ok((last_applied_index, last_applied_term))
    }

    pub(super) fn reset_serving_state_unlocked(&self, recovery: Option<&mut LocalRecovery>) {
        let cells = self.grant_fences.lock().unwrap_or_else(|e| e.into_inner());
        let orders: Vec<_> = cells
            .values()
            .map(|cell| cell.order.write().unwrap_or_else(|e| e.into_inner()))
            .collect();
        let old_entries: Vec<Arc<ObjectEntry>> = {
            let mut cat = self.catalog.write().unwrap_or_else(|e| e.into_inner());
            let old: Vec<_> = std::mem::take(&mut cat.by_id).into_values().collect();
            cat.by_name.clear();
            cat.next_object_id = 1;
            {
                let mut cur_sessions = self.sessions.lock().unwrap_or_else(|e| e.into_inner());
                let floor = self
                    .min_next_session_id
                    .load(Ordering::Acquire)
                    .max(cur_sessions.next_session_id());
                let mut fresh_sessions = SessionTable::new();
                fresh_sessions.raise_next_session_id(floor);
                self.record_next_session_id_floor(fresh_sessions.next_session_id());
                *cur_sessions = fresh_sessions;
            }
            for cell in cells.values() {
                cell.moved();
            }
            self.reaper.replace_all(
                &old,
                HashMap::with_hasher(FastBuildHasher::new()),
                BTreeSet::new(),
            );
            old
        };
        drop(orders);
        drop(cells);
        self.any_durable_default.store(false, Ordering::Release);
        for old in old_entries {
            old.close_and_wake();
        }
        if let Some(base) = recovery {
            base.replayed_through = 0;
            base.unattached.clear();
        }
        self.apply_queues.image_replaced();
    }
}

enum FrozenPrimitiveBody {
    Ring(FrozenRing),
    Queue(FrozenQueue),
    Dict(FrozenDict),
    Counter(FrozenCounter),
    Lock(FrozenLock),
    Future(FrozenFuture),
}

struct FrozenObjectEntry {
    object_id: u64,
    create_params: CreateOrOpenReq,
    body: FrozenPrimitiveBody,
    session_id: u64,
    standalone_expires_at_ms: u64,
}

struct FrozenSessionEntry {
    session_id: u64,
    ttl_ms: u64,
    expires_at_ms: u64,
    label: String,
}

struct FrozenSessions {
    next_session_id: u64,
    entries: Vec<FrozenSessionEntry>,
    fenced_sessions: Vec<(u64, JobId, JobFence)>,
    highest_epochs: Vec<(JobId, JobFence)>,
    held_locks: Vec<(u64, u64, u64, String)>,
}

/// Point-in-time frozen snapshot of [`DataService`] state captured with O(1) `Arc::clone`
/// payload handles so expensive encoding, CRC32C, and disk persistence can run off the
/// Raft actor thread without blocking heartbeats or proposals.
pub struct FrozenDataSnapshot {
    last_applied_index: u64,
    last_applied_term: LeaderTerm,
    next_object_id: u64,
    entries: Vec<FrozenObjectEntry>,
    sessions: FrozenSessions,
    estimated_capacity: usize,
    spiller: BlobSpiller,
}

impl FrozenDataSnapshot {
    /// Encode this point-in-time frozen snapshot into the canonical `RVDS` v4 binary format
    /// with trailing CRC32C checksum.
    pub fn encode(mut self) -> Result<Vec<u8>, DataError> {
        self.entries.sort_unstable_by_key(|e| e.object_id);

        let mut w = BinWriter::with_capacity(self.estimated_capacity);
        w.write_raw(&DATA_SNAPSHOT_MAGIC);
        w.write_u16(DATA_SNAPSHOT_VERSION);
        w.write_u16(0); // reserved
        w.write_u64(self.last_applied_index);
        w.write_u64(self.last_applied_term.0);
        w.write_u64(self.next_object_id);
        w.write_u32(self.entries.len() as u32);

        for entry in self.entries {
            w.write_u64(entry.object_id);
            entry.create_params.encode(&mut w);
            let len_pos = w.len();
            w.write_u32(0); // patched with body length below
            let body_start = w.len();
            match entry.body {
                FrozenPrimitiveBody::Ring(ring) => ring.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Queue(queue) => queue.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Dict(dict) => dict.encode(&self.spiller, &mut w)?,
                FrozenPrimitiveBody::Counter(counter) => counter.encode(&mut w),
                FrozenPrimitiveBody::Lock(lock) => lock.encode(&mut w),
                FrozenPrimitiveBody::Future(fut) => fut.encode(&self.spiller, &mut w)?,
            }
            let body_len = u32::try_from(w.len() - body_start)
                .map_err(|_| DataError::InternalError("snapshot body exceeds u32::MAX".into()))?;
            w.patch_u32(len_pos, body_len);
            w.write_u64(entry.session_id);
            w.write_u64(entry.standalone_expires_at_ms);
        }

        let FrozenSessions {
            next_session_id,
            entries: sess_entries,
            fenced_sessions,
            highest_epochs,
            mut held_locks,
        } = self.sessions;
        w.write_u64(next_session_id);
        w.write_u32(sess_entries.len() as u32);
        for s in sess_entries {
            w.write_u64(s.session_id);
            w.write_u64(s.ttl_ms);
            w.write_u64(s.expires_at_ms);
            w.write_str(&s.label);
        }
        // Optional trailing section (omitted when all three tables are empty): per-session
        // fencing bindings, highest per-job placement epochs, and session-bound lock ownership.
        if !fenced_sessions.is_empty() || !highest_epochs.is_empty() || !held_locks.is_empty() {
            held_locks.sort_unstable_by(|a, b| (a.0, a.1, &a.3).cmp(&(b.0, b.1, &b.3)));
            w.write_u32(fenced_sessions.len() as u32);
            for (sid, job_id, fence) in fenced_sessions {
                w.write_u64(sid);
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
            }
            w.write_u32(highest_epochs.len() as u32);
            for (job_id, fence) in highest_epochs {
                w.write_u16(job_id.shard);
                w.write_u64(job_id.sequence);
                w.write_u64(fence.incarnation);
                w.write_u64(fence.epoch);
            }
            w.write_u32(held_locks.len() as u32);
            for (sid, oid, token, holder_id) in held_locks {
                w.write_u64(sid);
                w.write_u64(oid);
                w.write_u64(token);
                w.write_str(&holder_id);
            }
        }

        let checksum = crc32c(w.as_slice());
        w.write_u32(checksum);
        Ok(w.into_vec())
    }
}

/// Exact serialized byte size of the `SessionTable` section in an `RVDS` v4 snapshot,
/// including the optional trailing fencing, placement-epoch, and session-bound held-lock tables.
fn estimated_sessions_snapshot_bytes(sessions: &SessionTable) -> usize {
    let sess_entries = sessions.entries();
    let mut total = 12usize; // next_session_id(8) + count(4)
    let mut fenced_count = 0usize;
    let mut held_locks_count = 0usize;
    let mut held_locks_bytes = 0usize;
    for s in sess_entries {
        // session_id(8) + ttl_ms(8) + expires_at_ms(8) + label_len(4) + label
        total = total.saturating_add(28).saturating_add(s.label.len());
        if s.fencing.is_some() {
            fenced_count += 1;
        }
        for (_, holder_id) in s.held_locks.keys() {
            held_locks_count += 1;
            // session_id(8) + object_id(8) + token(8) + holder_id_len(4) + holder_id
            held_locks_bytes = held_locks_bytes
                .saturating_add(28)
                .saturating_add(holder_id.len());
        }
    }
    let highest_epochs_count = sessions.highest_fences().len();
    if fenced_count > 0 || highest_epochs_count > 0 || held_locks_count > 0 {
        // Three u32 section counts (12) + fenced(34 each) + highest_epochs(26 each) + held_locks.
        total = total
            .saturating_add(12)
            .saturating_add(fenced_count.saturating_mul(34))
            .saturating_add(highest_epochs_count.saturating_mul(26))
            .saturating_add(held_locks_bytes);
    }
    total
}

/// Compute the pre-check ceiling for `estimated_snapshot_bytes()` given a clamped
/// `max_snapshot_bytes` limit.
///
/// For limits >= 1 MiB, subtracts [`RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES`] (64 KiB) so minor
/// framing/lock-metadata variance never triggers a wasted synchronous `encode_snapshot()`.
/// For smaller limits, caps the margin at `max_snapshot_bytes / 16` so valid small ceilings
/// (e.g. <= 64 KiB) never underflow to `0` and silently disable compaction.
#[inline]
pub(super) fn effective_raft_snapshot_ceiling(max_snapshot_bytes: u64) -> u64 {
    let margin = RAFT_SNAPSHOT_SAFETY_MARGIN_BYTES.min(max_snapshot_bytes / 16);
    max_snapshot_bytes.saturating_sub(margin)
}

/// Compute the effective applied-bytes trigger for automatic Raft compaction.
///
/// Only the adaptive `2 * last_snapshot_bytes` term is capped at `2 * max_snapshot_bytes`;
/// the configured `cfg_compact_bytes` floor (e.g. default `64 MiB` or higher operator values)
/// is never clamped downward.
#[inline]
pub(super) fn effective_raft_compact_bytes(
    cfg_compact_bytes: u64,
    last_snapshot_bytes: u64,
    max_snapshot_bytes: u64,
) -> u64 {
    if cfg_compact_bytes >= RAFT_COMPACT_ADAPTIVE_MIN_CFG_BYTES && last_snapshot_bytes > 0 {
        let adaptive = last_snapshot_bytes
            .saturating_mul(2)
            .min(max_snapshot_bytes.saturating_mul(2));
        cfg_compact_bytes.max(adaptive)
    } else {
        cfg_compact_bytes
    }
}
