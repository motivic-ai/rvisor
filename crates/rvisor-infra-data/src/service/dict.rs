use super::*;

impl DataService {
    // -----------------------------------------------------------------------
    // Dict (0x03xx)
    // -----------------------------------------------------------------------

    pub(super) fn seal_dict_value(
        &self,
        entry: &ObjectEntry,
        key: &[u8],
        plaintext: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        let Some(ref lock) = self.cfg.encryption_key_ring else {
            return Err(DataError::InvalidArgument(
                "encrypted dict operation requires server encryption key ring".into(),
            ));
        };
        let aad = build_entry_aad(&entry.meta.namespace, &entry.meta.name, key);
        let ring = lock.read().unwrap_or_else(|e| e.into_inner());
        seal(&ring, &aad, plaintext)
    }

    pub(super) fn unseal_dict_value(
        &self,
        entry: &ObjectEntry,
        key: &[u8],
        ciphertext: &[u8],
    ) -> Result<Vec<u8>, DataError> {
        let Some(ref lock) = self.cfg.encryption_key_ring else {
            return Err(DataError::InvalidArgument(
                "encrypted dict operation requires server encryption key ring".into(),
            ));
        };
        let aad = build_entry_aad(&entry.meta.namespace, &entry.meta.name, key);
        let ring = lock.read().unwrap_or_else(|e| e.into_inner());
        unseal(&ring, &aad, ciphertext)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_dict_get(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_slice()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictGet)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && (entry.meta.encrypted || !stale_ok) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictGet, flags, payload)?;
            if !entry.meta.encrypted {
                // Refresh local cache from authoritative home-leader response.
                let mut rr = BinReader::new(&resp);
                if let Ok(rcount) = rr.read_checked_count(1)
                    && rcount == keys.len()
                {
                    for &k in &keys {
                        if let Ok(present) = rr.read_u8() {
                            if present == 1
                                && let (Ok(ver), Ok(val)) = (rr.read_u64(), rr.read_bytes_slice())
                                && let Ok(sv) = self.spiller.store_slice(val)
                            {
                                dict.apply_cache_put(k.to_vec(), sv, ver);
                            } else if present == 0 {
                                dict.apply_cache_delete(k);
                            }
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let eval_now_ms = (!follower_read).then(|| self.clock.now_unix_ms());
        if entry.meta.encrypted {
            let max_frame = MAX_DATA_FRAME_LEN as usize;
            let raw = dict.get_batch_raw(&keys, eval_now_ms);
            let start_len = out.len();
            out.write_u32(raw.len() as u32);
            for (k, item) in keys.iter().zip(raw) {
                match item {
                    Some((ver, val)) => {
                        let ciphertext = self.spiller.resolve_to_vec(&val)?;
                        let plaintext = self.unseal_dict_value(&entry, k, &ciphertext)?;
                        let next_wire = (out.len() - start_len)
                            .saturating_add(13)
                            .saturating_add(plaintext.len());
                        if next_wire > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                        out.write_u8(1);
                        out.write_u64(ver);
                        out.write_bytes(&plaintext);
                    }
                    None => {
                        let next_wire = (out.len() - start_len).saturating_add(1);
                        if next_wire > max_frame {
                            return Err(DataError::InvalidFrame(format!(
                                "DictGet response exceeds max frame size {MAX_DATA_FRAME_LEN}"
                            )));
                        }
                        out.write_u8(0);
                    }
                }
            }
            return Ok(());
        }
        dict.get_batch_into_writer(&keys, eval_now_ms, &self.spiller, out)
    }

    pub(super) fn handle_dict_put(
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
        let mut raw_pairs = Vec::with_capacity(count);
        for _ in 0..count {
            let k = r.read_bytes_slice()?;
            let v = r.read_bytes_slice()?;
            if k.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN || v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return Err(DataError::InvalidArgument(format!(
                    "DictPut entry exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            raw_pairs.push((k, v));
        }
        // Validate trailing bytes AND object kind BEFORE spilling anything to BlobStore!
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictPut)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictPut, flags, payload)?;
            if !entry.meta.encrypted {
                let mut rr = BinReader::new(&resp);
                if let Ok(ver) = rr.read_u64() {
                    for (k, v) in raw_pairs {
                        if let Ok(sv) = self.spiller.store_slice(v) {
                            dict.apply_cache_put(k.to_vec(), sv, ver);
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let mut pairs = Vec::with_capacity(raw_pairs.len());
        if entry.meta.encrypted {
            let max_encrypted = MAX_SINGLE_ITEM_PAYLOAD_LEN - ENVELOPE_OVERHEAD;
            for &(_, v) in &raw_pairs {
                if v.len() > max_encrypted {
                    return Err(DataError::InvalidArgument(format!(
                        "encrypted DictPut value exceeds max payload size {max_encrypted}"
                    )));
                }
            }
            for (k, v) in raw_pairs {
                let sealed = self.seal_dict_value(&entry, k, v)?;
                pairs.push((k.to_vec(), self.spiller.store_owned(sealed)?));
            }
        } else {
            for (k, v) in raw_pairs {
                pairs.push((k.to_vec(), self.spiller.store_slice(v)?));
            }
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (version, written) = if durable && !pairs.is_empty() {
            let inline = self.inline_wal_values();
            let est_bytes: usize = pairs
                .iter()
                .map(|(k, v)| {
                    4 + k.len()
                        + if !inline && v.is_spilled() {
                            38
                        } else {
                            5 + v.byte_len()
                        }
                })
                .sum();
            let mut w = BinWriter::with_capacity(24 + est_bytes);
            w.write_u8(WAL_CMD_DICT_PUT);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(pairs.len() as u32);
            for (k, v) in &pairs {
                w.write_bytes(k);
                self.spiller.encode_wal_value(v, inline, &mut w)?;
            }
            let entry_clone = Arc::clone(&entry);
            self.commit_ordered_durable(ctx, &entry, w.as_slice(), move || {
                let PrimitiveBody::Dict(ref d) = entry_clone.body else {
                    unreachable!();
                };
                d.put_batch(pairs, now_ms)
            })?
        } else {
            self.wait_replicated_read_applies(&entry, false)?;
            let is_empty = pairs.is_empty();
            let res = dict.put_batch_checked(self.mutation_check(caller), pairs, now_ms)?;
            ctx.observed = is_empty;
            res
        };
        if dict.has_expiring_entries() {
            self.reaper.register_local(&entry);
        }
        out.write_u64(version);
        out.write_u32(written);
        Ok(())
    }

    pub(super) fn handle_dict_delete(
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
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_vec()?);
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictDelete)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictDelete, flags, payload)?;
            for k in &keys {
                dict.apply_cache_delete(k);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (deleted, version) = if durable && !keys.is_empty() {
            let mut w = BinWriter::with_capacity(32 + keys.len() * 16);
            w.write_u8(WAL_CMD_DICT_DELETE);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(keys.len() as u32);
            for k in &keys {
                w.write_bytes(k);
            }
            let entry_clone = Arc::clone(&entry);
            self.commit_ordered_durable(ctx, &entry, w.as_slice(), move || {
                let PrimitiveBody::Dict(ref d) = entry_clone.body else {
                    unreachable!();
                };
                d.delete_batch(&keys, now_ms)
            })?
        } else {
            self.wait_replicated_read_applies(&entry, false)?;
            let res = dict.delete_batch_checked(self.mutation_check(caller), &keys, now_ms)?;
            ctx.observed = keys.is_empty();
            res
        };
        out.write_u32(deleted);
        out.write_u64(version);
        Ok(())
    }

    pub(super) fn handle_dict_cas(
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
        let key = r.read_bytes_vec()?;
        let expected = r.read_opt_bytes()?;
        let new_value = r.read_opt_bytes()?;
        r.finish()?;

        if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN
            || new_value
                .as_ref()
                .is_some_and(|v| v.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN)
        {
            return Err(DataError::InvalidArgument(format!(
                "DictCas key/value exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
            )));
        }

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictCas)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictCas, flags, payload)?;
            if !entry.meta.encrypted {
                let mut rr = BinReader::new(&resp);
                if let (Ok(swapped), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                    && swapped == 1
                {
                    match &new_value {
                        Some(v) => {
                            if let Ok(sv) = self.spiller.store_slice(v) {
                                dict.apply_cache_put(key, sv, ver);
                            }
                        }
                        None => dict.apply_cache_delete(&key),
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let resp = if entry.meta.encrypted {
            let max_encrypted = MAX_SINGLE_ITEM_PAYLOAD_LEN - ENVELOPE_OVERHEAD;
            if new_value.as_ref().is_some_and(|v| v.len() > max_encrypted) {
                return Err(DataError::InvalidArgument(format!(
                    "encrypted DictCas value exceeds max payload size {max_encrypted}"
                )));
            }
            if durable {
                let mut gate = self.durable_gate(ctx, &entry)?;
                entry.pending_applies.wait_empty(self)?;
                let (cur_pt, cur_ver) = match dict.get_raw(&key, Some(now_ms)) {
                    Some((ver, sv)) => {
                        let ct = self.spiller.resolve_to_vec(&sv)?;
                        (Some(self.unseal_dict_value(&entry, &key, &ct)?), ver)
                    }
                    None => (None, 0),
                };
                let matches = match (cur_pt.as_deref(), expected.as_deref()) {
                    (None, None) => true,
                    (Some(a), Some(b)) => a == b,
                    _ => false,
                };
                if !matches {
                    ctx.observed = true;
                    crate::proto::DictCasResp {
                        swapped: false,
                        version: cur_ver,
                        current: cur_pt,
                    }
                } else {
                    let stored_new = match &new_value {
                        Some(bytes) => {
                            let sealed = self.seal_dict_value(&entry, &key, bytes)?;
                            Some(self.spiller.store_owned(sealed)?)
                        }
                        None => None,
                    };
                    self.ensure_object_logged(ctx, &entry)?;
                    let mut w = BinWriter::with_capacity(64);
                    match &stored_new {
                        Some(sv) => {
                            w.write_u8(WAL_CMD_DICT_PUT);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(1);
                            w.write_bytes(&key);
                            self.spiller
                                .encode_wal_value(sv, self.inline_wal_values(), &mut w)?;
                        }
                        None => {
                            w.write_u8(WAL_CMD_DICT_DELETE);
                            w.write_u64(object_id);
                            w.write_u64(now_ms);
                            w.write_u32(1);
                            w.write_bytes(&key);
                        }
                    }
                    let version =
                        self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                            let PrimitiveBody::Dict(dict) = body else {
                                unreachable!()
                            };
                            dict.apply_cas_swap(key, stored_new, now_ms)
                        })?;
                    crate::proto::DictCasResp {
                        swapped: true,
                        version,
                        current: new_value,
                    }
                }
            } else {
                let stored_new = match &new_value {
                    Some(bytes) => {
                        let sealed = self.seal_dict_value(&entry, &key, bytes)?;
                        Some(self.spiller.store_owned(sealed)?)
                    }
                    None => None,
                };
                let key_for_aad = key.clone();
                dict.cas_with_stored_and_unseal_checked(
                    self.mutation_check(caller),
                    key,
                    expected.as_deref(),
                    stored_new,
                    new_value,
                    now_ms,
                    &self.spiller,
                    |ct| self.unseal_dict_value(&entry, &key_for_aad, ct),
                )?
            }
        } else {
            // Pre-spill candidate value ONCE (avoids double spilling on durable CAS!).
            let stored_new = match &new_value {
                Some(bytes) => Some(self.spiller.store_slice(bytes)?),
                None => None,
            };
            if durable {
                let mut gate = self.durable_gate(ctx, &entry)?;
                entry.pending_applies.wait_empty(self)?;
                match dict.preview_cas(&key, expected.as_deref(), now_ms, &self.spiller)? {
                    DictCasPreview::Mismatch { version, current } => {
                        ctx.observed = true;
                        crate::proto::DictCasResp {
                            swapped: false,
                            version,
                            current,
                        }
                    }
                    DictCasPreview::Match => {
                        self.ensure_object_logged(ctx, &entry)?;
                        let mut w = BinWriter::with_capacity(64);
                        match &stored_new {
                            Some(sv) => {
                                w.write_u8(WAL_CMD_DICT_PUT);
                                w.write_u64(object_id);
                                w.write_u64(now_ms);
                                w.write_u32(1);
                                w.write_bytes(&key);
                                self.spiller.encode_wal_value(
                                    sv,
                                    self.inline_wal_values(),
                                    &mut w,
                                )?;
                            }
                            None => {
                                w.write_u8(WAL_CMD_DICT_DELETE);
                                w.write_u64(object_id);
                                w.write_u64(now_ms);
                                w.write_u32(1);
                                w.write_bytes(&key);
                            }
                        }
                        let version = self.commit_serial(
                            ctx,
                            &entry,
                            &mut gate,
                            w.as_slice(),
                            move |body| {
                                let PrimitiveBody::Dict(dict) = body else {
                                    unreachable!()
                                };
                                dict.apply_cas_swap(key, stored_new, now_ms)
                            },
                        )?;
                        crate::proto::DictCasResp {
                            swapped: true,
                            version,
                            current: new_value,
                        }
                    }
                }
            } else {
                dict.cas_with_stored_checked(
                    self.mutation_check(caller),
                    key,
                    expected.as_deref(),
                    stored_new,
                    new_value,
                    now_ms,
                    &self.spiller,
                )?
            }
        };

        if dict.has_expiring_entries() {
            self.reaper.register_local(&entry);
        }
        out.write_u8(u8::from(resp.swapped));
        out.write_u64(resp.version);
        out.write_opt_bytes(resp.current.as_deref());
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_dict_keys(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let prefix = r.read_bytes_slice()?;
        let cursor = r.read_u64()?;
        let limit = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictKeys)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictKeys, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let eval_now_ms = (!follower_read).then(|| self.clock.now_unix_ms());
        let resp = dict.keys(prefix, cursor, limit, eval_now_ms);
        out.write_u64(resp.next_cursor);
        out.write_u8(u8::from(resp.done));
        out.write_u64(resp.total_len);
        out.write_u32(resp.keys.len() as u32);
        for k in resp.keys {
            out.write_bytes(&k);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_dict_scan(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let prefix = r.read_bytes_slice()?;
        let after_key = r.read_opt_bytes_slice()?;
        let limit = r.read_u32()?;
        let preview_bytes = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictScan)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictScan, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let now_ms = self.clock.now_unix_ms();
        // Encrypted dicts never expose value bytes in scan previews.
        let effective_preview_bytes = if entry.meta.encrypted {
            0
        } else {
            preview_bytes
        };
        let eval_now_ms = (!follower_read).then_some(now_ms);
        let res = dict.scan_into_writer(
            prefix,
            after_key,
            limit,
            effective_preview_bytes,
            now_ms,
            eval_now_ms,
            &self.spiller,
            out,
        );
        if dict.has_scan_index() {
            self.reaper.register_local(&entry);
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_dict_changes(
        &self,
        ctx: &mut RequestCtx,
        conn_id: u64,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        follower_read: bool,
        stream_id: u64,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let after_version = r.read_u64()?;
        let after_key = r.read_bytes_slice()?;
        let limit = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Dict,
            Opcode::DictChanges,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) && (entry.meta.encrypted || !stale_ok) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictChanges, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());
        let now_ms = self.clock.now_unix_ms();
        let eval_now_ms = (!follower_read).then_some(now_ms);
        let res = if entry.meta.encrypted {
            dict.changes_into_writer_with_unseal(
                after_version,
                after_key,
                limit,
                wait_ms,
                now_ms,
                eval_now_ms,
                &self.spiller,
                &self.shutdown,
                cancel_ref,
                |k, ct| self.unseal_dict_value(&entry, k, ct),
                out,
            )
        } else {
            dict.changes_into_writer(
                after_version,
                after_key,
                limit,
                wait_ms,
                now_ms,
                eval_now_ms,
                &self.spiller,
                &self.shutdown,
                cancel_ref,
                out,
            )
        };
        if dict.has_change_log() {
            self.reaper.register_local(&entry);
        }
        res?;
        if wait_ms > 0
            && let Err(err) = self.recheck_grant(caller)
        {
            out.clear();
            return Err(err);
        }
        Ok(())
    }

    pub(super) fn handle_dict_tx(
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
        let rc = r.read_checked_count(12)?;
        let mut read_checks = Vec::with_capacity(rc);
        for _ in 0..rc {
            let k = r.read_bytes_vec()?;
            let expected_ver = r.read_u64()?;
            read_checks.push((k, expected_ver));
        }
        let wc = r.read_checked_count(5)?;
        let mut raw_writes: Vec<(&[u8], Option<&[u8]>)> = Vec::with_capacity(wc);
        for _ in 0..wc {
            let op = r.read_u8()?;
            let key = r.read_bytes_slice()?;
            if key.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return Err(DataError::InvalidArgument(format!(
                    "DictTx key exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                )));
            }
            match op {
                1 => {
                    let value = r.read_bytes_slice()?;
                    if value.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                        return Err(DataError::InvalidArgument(format!(
                            "DictTx value exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                        )));
                    }
                    raw_writes.push((key, Some(value)));
                }
                2 => {
                    raw_writes.push((key, None));
                }
                other => {
                    return Err(DataError::InvalidFrame(format!(
                        "invalid DictTx write op {other}"
                    )));
                }
            }
        }
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictTx)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictTx, flags, payload)?;
            if !entry.meta.encrypted {
                let mut rr = BinReader::new(&resp);
                if let (Ok(committed), Ok(ver)) = (rr.read_u8(), rr.read_u64())
                    && committed == 1
                {
                    for (key, maybe_val) in raw_writes {
                        match maybe_val {
                            Some(val) => {
                                if let Ok(sv) = self.spiller.store_slice(val) {
                                    dict.apply_cache_put(key.to_vec(), sv, ver);
                                }
                            }
                            None => dict.apply_cache_delete(key),
                        }
                    }
                }
            }
            out.write_raw(&resp);
            return Ok(());
        }

        // Pre-spill all Put values ONCE (avoids double spilling for WAL + memory!).
        let mut prepared = Vec::with_capacity(raw_writes.len());
        if entry.meta.encrypted {
            let max_encrypted = MAX_SINGLE_ITEM_PAYLOAD_LEN - ENVELOPE_OVERHEAD;
            for &(_, maybe_val) in &raw_writes {
                if let Some(val) = maybe_val
                    && val.len() > max_encrypted
                {
                    return Err(DataError::InvalidArgument(format!(
                        "encrypted DictTx value exceeds max payload size {max_encrypted}"
                    )));
                }
            }
            for (key, maybe_val) in raw_writes {
                match maybe_val {
                    Some(val) => {
                        let sealed = self.seal_dict_value(&entry, key, val)?;
                        prepared.push(PreparedDictTxWrite::Put(
                            key.to_vec(),
                            self.spiller.store_owned(sealed)?,
                        ));
                    }
                    None => prepared.push(PreparedDictTxWrite::Delete(key.to_vec())),
                }
            }
        } else {
            for (key, maybe_val) in raw_writes {
                match maybe_val {
                    Some(val) => {
                        prepared.push(PreparedDictTxWrite::Put(
                            key.to_vec(),
                            self.spiller.store_slice(val)?,
                        ));
                    }
                    None => prepared.push(PreparedDictTxWrite::Delete(key.to_vec())),
                }
            }
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let new_version = if durable {
            let mut gate = self.durable_gate(ctx, &entry)?;
            entry.pending_applies.wait_empty(self)?;
            dict.validate_tx(&read_checks, now_ms)?;
            self.ensure_object_logged(ctx, &entry)?;
            let mut w = BinWriter::with_capacity(64 + prepared.len() * 32);
            w.write_u8(WAL_CMD_DICT_TX);
            w.write_u64(object_id);
            w.write_u64(now_ms);
            w.write_u32(prepared.len() as u32);
            let inline = self.inline_wal_values();
            for item in &prepared {
                match item {
                    PreparedDictTxWrite::Put(key, sv) => {
                        w.write_u8(1);
                        w.write_bytes(key);
                        self.spiller.encode_wal_value(sv, inline, &mut w)?;
                    }
                    PreparedDictTxWrite::Delete(key) => {
                        w.write_u8(2);
                        w.write_bytes(key);
                    }
                }
            }
            self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                let PrimitiveBody::Dict(dict) = body else {
                    unreachable!()
                };
                dict.apply_prepared_tx(prepared, now_ms)
            })?
        } else {
            dict.tx_prepared_checked(self.mutation_check(caller), &read_checks, prepared, now_ms)?
        };

        if dict.has_expiring_entries() {
            self.reaper.register_local(&entry);
        }
        out.write_u8(1);
        out.write_u64(new_version);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_dict_len(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
        follower_read: bool,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictLen)?;
        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictLen, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        let eval_now_ms = (!follower_read).then(|| self.clock.now_unix_ms());
        out.write_u64(dict.len_at(eval_now_ms));
        Ok(())
    }

    pub(super) fn handle_dict_clear(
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
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Dict, Opcode::DictClear)?;
        let PrimitiveBody::Dict(ref dict) = entry.body else {
            unreachable!();
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::DictClear, flags, payload)?;
            dict.clear(self.clock.now_unix_ms());
            out.write_raw(&resp);
            return Ok(());
        }

        let now_ms = self.clock.now_unix_ms();
        let durable = durable_flag || entry.meta.durable_default;
        let (cleared, version) = if durable {
            let mut gate = self.durable_gate(ctx, &entry)?;
            entry.pending_applies.wait_empty(self)?;
            if dict.is_empty() {
                ctx.observed = true;
                (0, dict.version())
            } else {
                self.ensure_object_logged(ctx, &entry)?;
                let mut w = BinWriter::with_capacity(24);
                w.write_u8(WAL_CMD_DICT_CLEAR);
                w.write_u64(object_id);
                w.write_u64(now_ms);
                self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                    let PrimitiveBody::Dict(dict) = body else {
                        unreachable!()
                    };
                    dict.clear(now_ms)
                })?
            }
        } else {
            dict.clear_checked(self.mutation_check(caller), now_ms)?
        };
        out.write_u64(cleared);
        out.write_u64(version);
        Ok(())
    }
}
