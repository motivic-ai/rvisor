use crate::error::DataError;
use crate::proto::{
    BinReader, CounterCasResp, CounterDeltaSlot, DictCasResp, DictChangeEntry, DictChangesResp,
    DictDeltaEntry, DictGetItem, DictKeysResp, DictScanEntry, DictScanResp, DictTxWrite,
    FLAG_DURABLE, FLAG_STALE_OK, FutureAwaitResp, FutureSubscribeResp, LockAcquireResp,
    LockCheckResp, LockMode, LockRenewResp, Opcode,
};

use super::DataClient;

impl DataClient {
    // -----------------------------------------------------------------------
    // Dict
    // -----------------------------------------------------------------------

    pub fn dict_get<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        keys: &[K],
        stale_ok: bool,
    ) -> Result<Vec<Option<DictGetItem>>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(keys.len() as u32);
        for k in keys {
            self.req_buf.write_bytes(k.as_ref());
        }
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(1)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let present = r.read_bool_u8("present")?;
            if present {
                let version = r.read_u64()?;
                let value = r.read_bytes_vec()?;
                out.push(Some(DictGetItem { version, value }));
            } else {
                out.push(None);
            }
        }
        r.finish()?;
        Ok(out)
    }

    pub fn dict_put<K: AsRef<[u8]>, V: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        pairs: &[(K, V)],
        durable: bool,
    ) -> Result<(u64, u32), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(pairs.len() as u32);
        for (k, v) in pairs {
            self.req_buf.write_bytes(k.as_ref());
            self.req_buf.write_bytes(v.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictPut, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let version = r.read_u64()?;
        let written = r.read_u32()?;
        r.finish()?;
        Ok((version, written))
    }

    pub fn dict_delete<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        keys: &[K],
        durable: bool,
    ) -> Result<(u32, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(keys.len() as u32);
        for k in keys {
            self.req_buf.write_bytes(k.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictDelete, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let deleted = r.read_u32()?;
        let version = r.read_u64()?;
        r.finish()?;
        Ok((deleted, version))
    }

    pub fn dict_cas(
        &mut self,
        object_id: u64,
        key: &[u8],
        expected: Option<&[u8]>,
        new_value: Option<&[u8]>,
        durable: bool,
    ) -> Result<DictCasResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(key);
        self.req_buf.write_opt_bytes(expected);
        self.req_buf.write_opt_bytes(new_value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictCas, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = DictCasResp {
            swapped: r.read_bool_u8("swapped")?,
            version: r.read_u64()?,
            current: r.read_opt_bytes()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn dict_keys(
        &mut self,
        object_id: u64,
        prefix: &[u8],
        cursor: u64,
        limit: u32,
        stale_ok: bool,
    ) -> Result<DictKeysResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(prefix);
        self.req_buf.write_u64(cursor);
        self.req_buf.write_u32(limit);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictKeys, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let next_cursor = r.read_u64()?;
        let done = r.read_bool_u8("done")?;
        let total_len = r.read_u64()?;
        let count = r.read_checked_count(4)?;
        let mut keys = Vec::with_capacity(count);
        for _ in 0..count {
            keys.push(r.read_bytes_vec()?);
        }
        r.finish()?;
        Ok(DictKeysResp {
            next_cursor,
            done,
            total_len,
            keys,
        })
    }

    pub fn dict_scan(
        &mut self,
        object_id: u64,
        prefix: &[u8],
        after_key: Option<&[u8]>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<DictScanResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_bytes(prefix);
        self.req_buf.write_opt_bytes(after_key);
        self.req_buf.write_u32(limit);
        self.req_buf.write_u32(preview_bytes);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictScan, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let dict_version = r.read_u64()?;
        let live_len = r.read_u64()?;
        let count = r.read_checked_count(24)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let version = r.read_u64()?;
            let value_len = r.read_u64()?;
            let preview = r.read_bytes_vec()?;
            entries.push(DictScanEntry {
                key,
                version,
                value_len,
                preview,
            });
        }
        r.finish()?;
        Ok(DictScanResp {
            done,
            dict_version,
            live_len,
            entries,
        })
    }

    pub fn dict_changes(
        &mut self,
        object_id: u64,
        after_version: u64,
        after_key: &[u8],
        limit: u32,
        wait_ms: u32,
        stale_ok: bool,
    ) -> Result<DictChangesResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(after_version);
        self.req_buf.write_bytes(after_key);
        self.req_buf.write_u32(limit);
        self.req_buf.write_u32(wait_ms);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictChanges, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let epoch = r.read_u64()?;
        let current_version = r.read_u64()?;
        let reset_required = r.read_bool_u8("reset_required")?;
        let done = r.read_bool_u8("done")?;
        let count = r.read_checked_count(14)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let key = r.read_bytes_vec()?;
            let version = r.read_u64()?;
            let deleted = r.read_bool_u8("deleted")?;
            let value = r.read_opt_bytes()?;
            entries.push(DictChangeEntry {
                key,
                version,
                deleted,
                value,
            });
        }
        r.finish()?;
        Ok(DictChangesResp {
            epoch,
            current_version,
            reset_required,
            done,
            entries,
        })
    }

    pub fn dict_tx<K: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        read_checks: &[(K, u64)],
        writes: &[DictTxWrite],
        durable: bool,
    ) -> Result<(bool, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(read_checks.len() as u32);
        for (k, expected_ver) in read_checks {
            self.req_buf.write_bytes(k.as_ref());
            self.req_buf.write_u64(*expected_ver);
        }
        self.req_buf.write_u32(writes.len() as u32);
        for w in writes {
            match w {
                DictTxWrite::Put { key, value } => {
                    self.req_buf.write_u8(1);
                    self.req_buf.write_bytes(key);
                    self.req_buf.write_bytes(value);
                }
                DictTxWrite::Delete { key } => {
                    self.req_buf.write_u8(2);
                    self.req_buf.write_bytes(key);
                }
            }
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictTx, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let committed = r.read_bool_u8("committed")?;
        let new_version = r.read_u64()?;
        r.finish()?;
        Ok((committed, new_version))
    }

    pub fn dict_len(&mut self, object_id: u64, stale_ok: bool) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::DictLen, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let len = r.read_u64()?;
        r.finish()?;
        Ok(len)
    }

    pub fn dict_clear(&mut self, object_id: u64, durable: bool) -> Result<(u64, u64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::DictClear, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let cleared = r.read_u64()?;
        let version = r.read_u64()?;
        r.finish()?;
        Ok((cleared, version))
    }

    // -----------------------------------------------------------------------
    // Counter
    // -----------------------------------------------------------------------

    pub fn counter_add(
        &mut self,
        object_id: u64,
        delta: i64,
        durable: bool,
    ) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(delta);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterAdd, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }

    pub fn counter_get(&mut self, object_id: u64, stale_ok: bool) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::CounterGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }

    pub fn counter_set(
        &mut self,
        object_id: u64,
        value: i64,
        durable: bool,
    ) -> Result<(i64, i64), DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterSet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let prev = r.read_i64()?;
        let val = r.read_i64()?;
        r.finish()?;
        Ok((prev, val))
    }

    pub fn counter_cas(
        &mut self,
        object_id: u64,
        expected: i64,
        new_value: i64,
        durable: bool,
    ) -> Result<CounterCasResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_i64(expected);
        self.req_buf.write_i64(new_value);
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::CounterCas, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = CounterCasResp {
            swapped: r.read_bool_u8("swapped")?,
            current_value: r.read_i64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Lock / RLock / RWLock
    // -----------------------------------------------------------------------

    pub fn lock_acquire(
        &mut self,
        object_id: u64,
        holder_id: &str,
        mode: LockMode,
        ttl_ms: u64,
        wait_ms: u32,
    ) -> Result<LockAcquireResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u8(mode as u8);
        self.req_buf.write_u64(ttl_ms);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::LockAcquire, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockAcquireResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
            reentrant_depth: r.read_u32()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn lock_release(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.call_unary(Opcode::LockRelease, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let remaining = r.read_u32()?;
        r.finish()?;
        Ok(remaining)
    }

    pub fn lock_renew(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
        ttl_ms: u64,
    ) -> Result<LockRenewResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.req_buf.write_u64(ttl_ms);
        self.call_unary(Opcode::LockRenew, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockRenewResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn lock_check(
        &mut self,
        object_id: u64,
        holder_id: &str,
        fencing_token: u64,
    ) -> Result<LockCheckResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(holder_id);
        self.req_buf.write_u64(fencing_token);
        self.call_unary(Opcode::LockCheck, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = LockCheckResp {
            fencing_token: r.read_u64()?,
            expires_at_ms: r.read_u64()?,
            reentrant_depth: r.read_u32()?,
            recall_pending: r.read_bool_u8("recall_pending")?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Future
    // -----------------------------------------------------------------------

    pub fn future_resolve(
        &mut self,
        object_id: u64,
        write_token: u128,
        is_error: bool,
        error_code: u32,
        payload: &[u8],
    ) -> Result<u64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(write_token);
        self.req_buf.write_u8(u8::from(is_error));
        self.req_buf.write_u32(error_code);
        self.req_buf.write_bytes(payload);
        self.call_unary(Opcode::FutureResolve, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resolved_at_ms = r.read_u64()?;
        r.finish()?;
        Ok(resolved_at_ms)
    }

    pub fn future_await(
        &mut self,
        object_id: u64,
        read_token: u128,
        wait_ms: u32,
    ) -> Result<FutureAwaitResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(read_token);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::FutureAwait, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = FutureAwaitResp {
            resolved: r.read_bool_u8("resolved")?,
            is_error: r.read_bool_u8("is_error")?,
            error_code: r.read_u32()?,
            payload: r.read_bytes_vec()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn future_subscribe(
        &mut self,
        object_id: u64,
        read_token: u128,
        subscriber_id: &str,
        wait_ms: u32,
    ) -> Result<FutureSubscribeResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u128(read_token);
        self.req_buf.write_str(subscriber_id);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::FutureSubscribe, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = FutureSubscribeResp {
            delivered: r.read_bool_u8("delivered")?,
            delivery_id: r.read_u64()?,
            is_error: r.read_bool_u8("is_error")?,
            error_code: r.read_u32()?,
            payload: r.read_bytes_vec()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn future_ack_notification(
        &mut self,
        object_id: u64,
        delivery_id: u64,
    ) -> Result<bool, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(delivery_id);
        self.call_unary(Opcode::FutureAckNotification, FLAG_DURABLE)?;
        let mut r = BinReader::new(&self.resp_buf);
        let acked = r.read_bool_u8("acked")?;
        r.finish()?;
        Ok(acked)
    }

    // -----------------------------------------------------------------------
    // Replication & Cross-Region Sync
    // -----------------------------------------------------------------------

    pub fn sync_dict_delta(
        &mut self,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        deltas: &[DictDeltaEntry],
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u32(source_region_id);
        self.req_buf.write_u32(deltas.len() as u32);
        for d in deltas {
            self.req_buf.write_bytes(&d.key);
            self.req_buf.write_u8(u8::from(d.deleted));
            self.req_buf.write_u64(d.hlc_ms);
            self.req_buf.write_u32(d.logical);
            self.req_buf.write_u32(d.region_id);
            self.req_buf.write_bytes(&d.value);
        }
        self.call_unary(Opcode::SyncDictDelta, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let merged = r.read_u32()?;
        r.finish()?;
        Ok(merged)
    }

    pub fn sync_counter_delta(
        &mut self,
        namespace: &str,
        name: &str,
        source_region_id: u32,
        slots: &[CounterDeltaSlot],
    ) -> Result<i64, DataError> {
        self.req_buf.clear();
        self.req_buf.write_str(namespace);
        self.req_buf.write_str(name);
        self.req_buf.write_u32(source_region_id);
        self.req_buf.write_u32(slots.len() as u32);
        for s in slots {
            self.req_buf.write_u32(s.region_id);
            self.req_buf.write_u64(s.pos);
            self.req_buf.write_u64(s.neg);
        }
        self.call_unary(Opcode::SyncCounterDelta, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let val = r.read_i64()?;
        r.finish()?;
        Ok(val)
    }
}
