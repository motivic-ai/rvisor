use super::*;

impl DataService {
    /// Store batch spans with single-item size validation, zero-copy `SharedSlice` on the hot
    /// path, and owned inline copies when large sibling payloads spill to `rvisor-blob` (so
    /// small items never pin an oversized request buffer in memory).
    pub(super) fn store_batch_spans(
        &self,
        payload: Vec<u8>,
        spans: &[(u32, u32)],
    ) -> (Result<Vec<StoredValue>, DataError>, Vec<u8>) {
        let (res, recycled, _wire) = self.store_batch_spans_with_wire(payload, spans);
        (res, recycled)
    }

    fn store_batch_spans_with_wire(
        &self,
        payload: Vec<u8>,
        spans: &[(u32, u32)],
    ) -> StoredBatchWithWire {
        let mut any_spilled = false;
        let mut inline_bytes = 0usize;
        for &(_, len) in spans {
            let len_usize = len as usize;
            if len_usize > MAX_SINGLE_ITEM_PAYLOAD_LEN {
                return (
                    Err(DataError::InvalidArgument(format!(
                        "item payload length {len_usize} exceeds max {MAX_SINGLE_ITEM_PAYLOAD_LEN}"
                    ))),
                    payload,
                    None,
                );
            }
            if len_usize > self.spiller.threshold() {
                any_spilled = true;
            } else {
                inline_bytes = inline_bytes.saturating_add(len_usize);
            }
        }

        let avoid_pinning =
            any_spilled && payload.len() > inline_bytes.saturating_mul(2).saturating_add(4096);
        if avoid_pinning {
            let mut stored = Vec::with_capacity(spans.len());
            for &(start, len) in spans {
                let s = start as usize;
                let e = s + (len as usize);
                match self.spiller.store_slice(&payload[s..e]) {
                    Ok(sv) => stored.push(sv),
                    Err(err) => return (Err(err), payload, None),
                }
            }
            return (Ok(stored), payload, None);
        }

        let shared_buf = Arc::new(payload);
        let mut stored = Vec::with_capacity(spans.len());
        for &(start, len) in spans {
            match self.spiller.store_shared(&shared_buf, start, len) {
                Ok(sv) => stored.push(sv),
                Err(err) => {
                    let recycled = Arc::try_unwrap(shared_buf).unwrap_or_default();
                    return (Err(err), recycled, None);
                }
            }
        }
        let inline_wire = if !any_spilled { Some(shared_buf) } else { None };
        (Ok(stored), Vec::new(), inline_wire)
    }

    // -----------------------------------------------------------------------
    // Ring (0x01xx)
    // -----------------------------------------------------------------------

    pub(super) fn handle_ring_append_owned(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        durable_flag: bool,
        payload: Vec<u8>,
        out: &mut BinWriter,
    ) -> (Result<(), DataError>, Vec<u8>) {
        let parsed = (|| -> Result<(u64, Vec<(u32, u32)>), DataError> {
            let mut r = BinReader::new(&payload);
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
            Err(err) => return (Err(err), payload),
        };

        let entry = match self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Ring,
            Opcode::RingAppend,
        ) {
            Ok(e) => e,
            Err(err) => return (Err(err), payload),
        };
        if entry.is_remote_global(&self.cfg.region_name) {
            let res = self
                .forward_object_op(ctx, &entry, Opcode::RingAppend, flags, &payload)
                .map(|resp| out.write_raw(&resp));
            return (res, payload);
        }

        let (stored_res, recycled, inline_wire) = self.store_batch_spans_with_wire(payload, &spans);
        let stored = match stored_res {
            Ok(s) => s,
            Err(err) => return (Err(err), recycled),
        };

        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable && !stored.is_empty() {
            let entry_clone = Arc::clone(&entry);
            let commit_res = if let Some(raw_wire) = inline_wire {
                // Zero-copy fast path: raw wire payload is ALREADY `[object_id][count][bytes...]`.
                // Prefixing `WAL_CMD_RING_APPEND_INLINE` avoids allocating & copying multi-MiB
                // WAL buffers!
                self.commit_ordered_durable_prefixed(
                    ctx,
                    &entry,
                    &[WAL_CMD_RING_APPEND_INLINE],
                    &raw_wire,
                    move || {
                        let PrimitiveBody::Ring(ref ring) = entry_clone.body else {
                            unreachable!();
                        };
                        ring.append_batch(stored)
                    },
                )
            } else {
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
                let mut w = BinWriter::with_capacity(16 + est_bytes);
                w.write_u8(WAL_CMD_RING_APPEND);
                w.write_u64(object_id);
                w.write_u32(stored.len() as u32);
                for v in &stored {
                    if let Err(err) = self.spiller.encode_wal_value(v, inline, &mut w) {
                        return (Err(err), recycled);
                    }
                }
                self.commit_ordered_durable(ctx, &entry, w.as_slice(), move || {
                    let PrimitiveBody::Ring(ref ring) = entry_clone.body else {
                        unreachable!();
                    };
                    ring.append_batch(stored)
                })
            };
            match commit_res {
                Ok(r) => r,
                Err(err) => return (Err(err), recycled),
            }
        } else {
            if let Err(err) = self.wait_replicated_read_applies(&entry, false) {
                return (Err(err), recycled);
            }
            let PrimitiveBody::Ring(ref ring) = entry.body else {
                unreachable!();
            };
            let is_empty = stored.is_empty();
            let resp = match ring.append_batch_checked(self.mutation_check(caller), stored) {
                Ok(resp) => resp,
                Err(err) => return (Err(err), recycled),
            };
            ctx.observed = is_empty;
            resp
        };

        out.write_u64(resp.first_seq);
        out.write_u64(resp.last_seq);
        out.write_u64(resp.tail_seq);
        (Ok(()), recycled)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_ring_fetch(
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
        let reader_id = r.read_str_slice()?;
        let from_seq = r.read_u64()?;
        let max_items = r.read_u32()?;
        let max_bytes = r.read_u32()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Ring, Opcode::RingFetch)?;
        if !reader_id.is_empty() {
            authorize_reserved_write(caller, entry.meta.reserved_namespace, Opcode::RingFetch)?;
        }
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::RingFetch, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let stored_cursor = ring.fetch_into_writer_with_cursor_checked(
            self.mutation_check(caller),
            reader_id,
            from_seq,
            max_items,
            max_bytes,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
            out,
        )?;
        ctx.unlogged_effect = stored_cursor;
        Ok(())
    }

    pub(super) fn handle_ring_seek(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let reader_id = r.read_str_slice()?;
        let target_seq = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Ring, Opcode::RingSeek)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::RingSeek, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.seek_checked(self.mutation_check(caller), reader_id, target_seq)?;
        ctx.unlogged_effect = !reader_id.is_empty();
        out.write_u64(resp.new_cursor);
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        Ok(())
    }

    pub(super) fn handle_ring_stats(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        r.finish()?;

        let entry =
            self.lookup_object_kind(ctx, caller, object_id, ObjectKind::Ring, Opcode::RingStats)?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::RingStats, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, (flags & FLAG_STALE_OK) != 0)?;
        let PrimitiveBody::Ring(ref ring) = entry.body else {
            unreachable!();
        };
        let resp = ring.stats();
        out.write_u64(resp.earliest_seq);
        out.write_u64(resp.tail_seq);
        out.write_u64(resp.len);
        out.write_u64(resp.total_bytes);
        out.write_u64(resp.capacity);
        Ok(())
    }
}
