use super::*;

impl DataService {
    /// Push dirty regional CRDT deltas (`Dict` LWW-Element-Map and `Counter` PN-Counter) to all
    /// configured remote regional leaders without losing concurrent local updates, while driving
    /// per-region health transitions (`Healthy -> Degraded -> Blackout -> Recovering -> Healthy`)
    /// and full CRDT anti-entropy convergence for recovering peers.
    pub fn sync_cross_region_once(&self) -> usize {
        if self.remote_regions.is_empty() {
            return 0;
        }
        let peers = self.remote_regions.region_names();

        // Phase 1: Probe any `Blackout` peers to detect recovery (`Blackout -> Recovering`).
        let mut active_peers: Vec<String> = Vec::with_capacity(peers.len());
        let mut recovering_peers: HashSet<String> = HashSet::new();
        let mut any_blackout = false;
        for region in &peers {
            match self.remote_regions.region_health(region) {
                Some(RegionHealth::Blackout) => {
                    if self.remote_regions.probe_region(region).is_ok() {
                        active_peers.push(region.clone());
                        recovering_peers.insert(region.clone());
                    } else {
                        any_blackout = true;
                    }
                }
                Some(RegionHealth::Recovering) => {
                    active_peers.push(region.clone());
                    recovering_peers.insert(region.clone());
                }
                Some(_) => {
                    active_peers.push(region.clone());
                }
                None => {}
            }
        }

        let snapshot: Vec<Arc<ObjectEntry>> = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.by_id
                .values()
                .filter(|e| {
                    !e.meta.ephemeral
                        && e.meta.consistency == Consistency::Regional
                        && !self.creation_pending(e)
                        && matches!(e.body, PrimitiveBody::Dict(_) | PrimitiveBody::Counter(_))
                })
                .cloned()
                .collect()
        };

        let mut peer_had_sync: HashSet<String> = HashSet::new();
        let mut peer_failed: HashSet<String> = HashSet::new();
        let mut peer_unreachable: HashSet<String> = HashSet::new();
        let mut synced_ops = 0usize;
        // An object read across the apply of a parked write is left for the next round.
        let mut deferred = false;

        for entry in snapshot {
            let mut all_ok = !any_blackout;
            let mut send = |recovering: bool, to_region: &dyn Fn(&str) -> SyncSendOutcome| {
                for region in &active_peers {
                    if recovering_peers.contains(region) != recovering {
                        continue;
                    }
                    if peer_unreachable.contains(region) {
                        all_ok = false;
                        continue;
                    }
                    match to_region(region) {
                        SyncSendOutcome::Ok => {
                            peer_had_sync.insert(region.clone());
                            synced_ops += 1;
                        }
                        SyncSendOutcome::ConnectivityFailed => {
                            peer_had_sync.insert(region.clone());
                            all_ok = false;
                            peer_failed.insert(region.clone());
                            peer_unreachable.insert(region.clone());
                        }
                        SyncSendOutcome::PeerError => {
                            peer_had_sync.insert(region.clone());
                            all_ok = false;
                            peer_failed.insert(region.clone());
                        }
                        SyncSendOutcome::LocalFailed => {
                            all_ok = false;
                            peer_failed.insert(region.clone());
                        }
                    }
                }
            };
            match &entry.body {
                PrimitiveBody::Dict(dict) => {
                    // Dirty incremental deltas for steady-state (`Healthy` / `Degraded`) peers,
                    // and the full anti-entropy set for any `Recovering` peers.
                    let send_dict = |region: &str, deltas: &[DictDeltaEntry]| {
                        self.send_dict_deltas_batched(
                            region,
                            &entry.meta.namespace,
                            &entry.meta.name,
                            deltas,
                        )
                    };
                    let Some(dirty) =
                        self.apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                dict.has_dirty_deltas()
                                    .then(|| dict.export_dirty_deltas_with_gen(&self.spiller).ok())
                                    .flatten()
                                    .filter(|(_, deltas)| !deltas.is_empty())
                            })
                    else {
                        deferred = true;
                        continue;
                    };
                    let dirty_gen = dirty.map(|(gen_at_collect, deltas)| {
                        send(false, &|region| send_dict(region, &deltas));
                        gen_at_collect
                    });
                    if !recovering_peers.is_empty() {
                        let Some(full) = self
                            .apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                dict.export_deltas(true, false, &self.spiller).ok()
                            })
                        else {
                            deferred = true;
                            continue;
                        };
                        if let Some(deltas) = full.filter(|deltas| !deltas.is_empty()) {
                            send(true, &|region| send_dict(region, &deltas));
                        }
                    }
                    if all_ok && let Some(snap_gen) = dirty_gen {
                        dict.clear_dirty_up_to(snap_gen);
                    }
                }
                PrimitiveBody::Counter(counter) => {
                    let send_counter = |region: &str, slots: &[CounterDeltaSlot]| {
                        self.send_counter_deltas_batched(
                            region,
                            &entry.meta.namespace,
                            &entry.meta.name,
                            slots,
                        )
                    };
                    let Some(dirty) =
                        self.apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                counter
                                    .is_dirty()
                                    .then(|| counter.export_delta_with_gen())
                                    .filter(|(_, slots)| !slots.is_empty())
                            })
                    else {
                        deferred = true;
                        continue;
                    };
                    let dirty_gen = dirty.map(|(gen_at_collect, deltas)| {
                        send(false, &|region| send_counter(region, &deltas));
                        gen_at_collect
                    });
                    if !recovering_peers.is_empty() {
                        let Some(full) = self
                            .apply_queues
                            .collect_deltas_for(&entry.pending_applies, || {
                                counter.export_delta(false)
                            })
                        else {
                            deferred = true;
                            continue;
                        };
                        if !full.is_empty() {
                            send(true, &|region| send_counter(region, &full));
                        }
                    }
                    if all_ok && let Some(snap_gen) = dirty_gen {
                        counter.clear_dirty_up_to(snap_gen);
                    }
                }
                _ => {}
            }
        }

        // Phase 2: Probe any active peer that had no CRDT deltas to sync in this pass (or whose
        // sends only failed locally before reaching the peer) so blackout detection works even for
        // global-only, idle, or locally-failing regions.
        for region in &active_peers {
            if !peer_had_sync.contains(region) && self.remote_regions.probe_region(region).is_err()
            {
                peer_failed.insert(region.clone());
            }
        }

        // Phase 3: Promote `Recovering` (or `Degraded`) peers that completed this full sync pass
        // with zero failures back to `Healthy`.
        for region in &active_peers {
            // A recovering peer has not had the full set of a deferred object.
            if !peer_failed.contains(region) && !(deferred && recovering_peers.contains(region)) {
                self.remote_regions.complete_region_recovery(region);
            }
        }

        synced_ops
    }

    fn send_dict_deltas_batched(
        &self,
        region: &str,
        namespace: &str,
        name: &str,
        deltas: &[DictDeltaEntry],
    ) -> SyncSendOutcome {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let multi_batch_limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(max_frame);
        let header_len = 16usize
            .saturating_add(namespace.len())
            .saturating_add(name.len());
        let mut any_sent = false;
        let mut start = 0;
        while start < deltas.len() {
            let first_len = header_len.saturating_add(
                25usize
                    .saturating_add(deltas[start].key.len())
                    .saturating_add(deltas[start].value.len()),
            );
            if first_len > max_frame {
                return if any_sent {
                    SyncSendOutcome::PeerError
                } else {
                    SyncSendOutcome::LocalFailed
                };
            }
            let mut batch_len = first_len;
            let mut end = start + 1;
            while end < deltas.len() {
                let next_len = batch_len.saturating_add(
                    25usize
                        .saturating_add(deltas[end].key.len())
                        .saturating_add(deltas[end].value.len()),
                );
                if next_len > multi_batch_limit {
                    break;
                }
                batch_len = next_len;
                end += 1;
            }
            match self.remote_regions.send_dict_delta(
                region,
                namespace,
                name,
                self.cfg.region_id,
                &deltas[start..end],
            ) {
                Ok(_) => any_sent = true,
                Err(err) if is_connectivity_error(&err) => {
                    return SyncSendOutcome::ConnectivityFailed;
                }
                Err(DataError::InvalidFrame(_)) if !any_sent => {
                    return SyncSendOutcome::LocalFailed;
                }
                Err(_) => return SyncSendOutcome::PeerError,
            }
            start = end;
        }
        SyncSendOutcome::Ok
    }

    fn send_counter_deltas_batched(
        &self,
        region: &str,
        namespace: &str,
        name: &str,
        slots: &[CounterDeltaSlot],
    ) -> SyncSendOutcome {
        let max_frame = MAX_DATA_FRAME_LEN as usize;
        let header_len = 16usize
            .saturating_add(namespace.len())
            .saturating_add(name.len());
        if header_len.saturating_add(20) > max_frame {
            return SyncSendOutcome::LocalFailed;
        }
        let multi_batch_limit = crate::log::MAX_WAL_RECORD_PAYLOAD.min(max_frame);
        let max_slots = ((multi_batch_limit.saturating_sub(header_len)) / 20).max(1);
        let mut any_sent = false;
        for chunk in slots.chunks(max_slots) {
            match self.remote_regions.send_counter_delta(
                region,
                namespace,
                name,
                self.cfg.region_id,
                chunk,
            ) {
                Ok(_) => any_sent = true,
                Err(err) if is_connectivity_error(&err) => {
                    return SyncSendOutcome::ConnectivityFailed;
                }
                Err(DataError::InvalidFrame(_)) if !any_sent => {
                    return SyncSendOutcome::LocalFailed;
                }
                Err(_) => return SyncSendOutcome::PeerError,
            }
        }
        SyncSendOutcome::Ok
    }

    // -----------------------------------------------------------------------
    // Replication & Cross-Region Sync (0x07xx)
    // -----------------------------------------------------------------------

    pub(super) fn handle_sync_dict_delta(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        authorize_sync(caller, Opcode::SyncDictDelta)?;

        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let entry_count = r.read_checked_count(25)?;
        let mut deltas = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let key = r.read_bytes_vec()?;
            let deleted = r.read_bool_u8("deleted")?;
            let hlc_ms = r.read_u64()?;
            let logical = r.read_u32()?;
            let region_id = r.read_u32()?;
            let value = r.read_bytes_vec()?;
            if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN || value.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
            {
                return Err(DataError::InvalidArgument(format!(
                    "SyncDictDelta entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            deltas.push(DictDeltaEntry {
                key,
                deleted,
                hlc_ms,
                logical,
                region_id,
                value,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncDictDelta requires a named Dict".into(),
            ));
        }

        // Preserve `OBJ_FLAG_ENCRYPTED` if the named dict already exists locally as encrypted.
        let existing_encrypted = {
            let cat = self.catalog.read().unwrap_or_else(|e| e.into_inner());
            cat.get_by_name(&namespace, &name)
                .and_then(|id| cat.by_id.get(&id))
                .is_some_and(|e| e.meta.encrypted)
        };
        let mut open_req = CreateOrOpenReq::named(ObjectKind::Dict, namespace, name);
        if existing_encrypted {
            open_req.obj_flags |= OBJ_FLAG_ENCRYPTED;
        }

        // The entry the open resolved: its number alone can come to name another object.
        let (entry, _) = self.create_or_open_entry(ctx, open_req)?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_SYNC_OPEN.take() {
            hook();
        }
        if entry.meta.consistency == Consistency::Global {
            return Err(DataError::InvalidArgument(
                "SyncDictDelta cannot target a Consistency::Global Dict".into(),
            ));
        }
        self.confirm_opened(ctx, caller, &entry, Opcode::SyncDictDelta)?;
        if entry.meta.encrypted {
            for d in &deltas {
                if !d.deleted {
                    let _ = self.unseal_dict_value(&entry, &d.key, &d.value)?;
                }
            }
        }
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        let merged = if entry.meta.durable_default || self.log.is_replicated() {
            let mut gate = self.try_durable_gate(ctx, &entry)?;
            if dict.would_merge_any(&deltas) {
                self.ensure_object_logged(ctx, &entry)?;
                let mut w = BinWriter::with_capacity(64 + deltas.len() * 32);
                w.write_u8(WAL_CMD_DICT_MERGE_DELTA);
                w.write_u64(entry.meta.object_id);
                w.write_u32(deltas.len() as u32);
                for d in &deltas {
                    w.write_bytes(&d.key);
                    w.write_u8(u8::from(d.deleted));
                    w.write_u64(d.hlc_ms);
                    w.write_u32(d.logical);
                    w.write_u32(d.region_id);
                    w.write_bytes(&d.value);
                }
                let spiller = self.spiller.clone();
                self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Dict(dict) = body else {
                        unreachable!()
                    };
                    dict.merge_delta(deltas, &spiller)
                })??
            } else {
                0
            }
        } else {
            dict.merge_delta(deltas, &self.spiller)?
        };
        if dict.has_expiring_entries() {
            self.reaper.register_local(&entry);
        }
        out.write_u32(merged);
        Ok(())
    }

    pub(super) fn handle_sync_counter_delta(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        authorize_sync(caller, Opcode::SyncCounterDelta)?;

        let mut r = BinReader::new(payload);
        let namespace = r.read_string()?;
        let name = r.read_string()?;
        let _source_region_id = r.read_u32()?;
        let slot_count = r.read_checked_count(20)?;
        let mut slots = Vec::with_capacity(slot_count);
        for _ in 0..slot_count {
            let region_id = r.read_u32()?;
            let pos = r.read_u64()?;
            let neg = r.read_u64()?;
            slots.push(CounterDeltaSlot {
                region_id,
                pos,
                neg,
            });
        }
        r.finish()?;

        if name.is_empty() {
            return Err(DataError::InvalidArgument(
                "SyncCounterDelta requires a named Counter".into(),
            ));
        }

        let (entry, _) = self.create_or_open_entry(
            ctx,
            CreateOrOpenReq::named(ObjectKind::Counter, namespace, name),
        )?;
        #[cfg(test)]
        if let Some(hook) = abandoned::AFTER_SYNC_OPEN.take() {
            hook();
        }
        if entry.meta.consistency == Consistency::Global {
            return Err(DataError::InvalidArgument(
                "SyncCounterDelta cannot target a Consistency::Global Counter".into(),
            ));
        }
        self.confirm_opened(ctx, caller, &entry, Opcode::SyncCounterDelta)?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        let merged_value =
            if (entry.meta.durable_default || self.log.is_replicated()) && !slots.is_empty() {
                let mut gate = self.try_durable_gate(ctx, &entry)?;
                self.ensure_object_logged(ctx, &entry)?;
                let mut w = BinWriter::with_capacity(24 + slots.len() * 20);
                w.write_u8(WAL_CMD_COUNTER_MERGE_DELTA);
                w.write_u64(entry.meta.object_id);
                w.write_u32(slots.len() as u32);
                for s in &slots {
                    w.write_u32(s.region_id);
                    w.write_u64(s.pos);
                    w.write_u64(s.neg);
                }
                self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Counter(counter) = body else {
                        unreachable!()
                    };
                    counter.merge_delta(&slots)
                })?
            } else {
                // Nothing to log, but the value returned must not be behind a committed add.
                if self.log.is_replicated() && !entry.pending_applies.try_drain_empty() {
                    return Err(DataError::TxConflict(
                        "object has pending durable writes; retry cross-region sync".into(),
                    ));
                }
                counter.merge_delta(&slots)
            };
        out.write_i64(merged_value);
        Ok(())
    }
}
