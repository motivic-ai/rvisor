use super::*;

pub(super) fn encode_counter_add_wal(object_id: u64, delta: i64) -> Vec<u8> {
    let mut w = BinWriter::with_capacity(17);
    w.write_u8(WAL_CMD_COUNTER_ADD);
    w.write_u64(object_id);
    w.write_i64(delta);
    w.into_vec()
}

impl DataService {
    // -----------------------------------------------------------------------
    // Counter (0x04xx)
    // -----------------------------------------------------------------------

    pub(super) fn handle_counter_add(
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
        let delta = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Counter,
            Opcode::CounterAdd,
        )?;
        #[cfg(test)]
        if let Some(pause) = abandoned::AFTER_ADD_LOOKUP.take() {
            pause();
        }
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::CounterAdd, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let val = if durable {
            let wal = encode_counter_add_wal(object_id, delta);
            #[cfg(test)]
            if let Some(hook) = self.before_burst_or_add_gate.get() {
                hook(object_id, false);
            }
            let mut gate = self.durable_gate(ctx, &entry)?;
            if counter
                .is_safe_to_pipeline_add_with_pending(delta, entry.pending_applies.pending_count())
            {
                let entry_clone = Arc::clone(&entry);
                let enqueued = self.enqueue_pipelined_under_gate(
                    ctx,
                    &entry,
                    gate,
                    PipelinedWalPayload {
                        prefix: &[],
                        payload: &wal,
                    },
                    move || {
                        let PrimitiveBody::Counter(ref c) = entry_clone.body else {
                            unreachable!();
                        };
                        c.add(delta)
                    },
                )?;
                self.finish_pipelined_commit(ctx, &entry, enqueued)?
                    .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
            } else {
                entry.pending_applies.wait_empty(self)?;
                counter.validate_add(delta)?;
                self.ensure_object_logged(ctx, &entry)?;
                self.commit_serial(ctx, &entry, &mut gate, &wal, move |body| {
                    let PrimitiveBody::Counter(counter) = body else {
                        unreachable!()
                    };
                    counter.add(delta)
                })?
                .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
            }
        } else {
            counter.add_checked(self.mutation_check(caller), delta)?
        };
        out.write_i64(val);
        Ok(())
    }

    pub(super) fn handle_counter_get(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        stale_ok: bool,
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
            ObjectKind::Counter,
            Opcode::CounterGet,
        )?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) && !stale_ok {
            let resp = self.forward_object_op(ctx, &entry, Opcode::CounterGet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let Ok(val) = rr.read_i64() {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }
        self.wait_replicated_read_applies(&entry, stale_ok)?;
        out.write_i64(counter.get());
        Ok(())
    }

    pub(super) fn handle_counter_set(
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
        let value = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Counter,
            Opcode::CounterSet,
        )?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::CounterSet, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_prev), Ok(val)) = (rr.read_i64(), rr.read_i64()) {
                counter.apply_cache_value(val);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let (prev, val) = if durable {
            let mut gate = self.durable_gate(ctx, &entry)?;
            entry.pending_applies.wait_empty(self)?;
            counter.validate_set(value)?;
            self.ensure_object_logged(ctx, &entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_COUNTER_SET);
            w.write_u64(object_id);
            w.write_i64(value);
            self.commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                let PrimitiveBody::Counter(counter) = body else {
                    unreachable!()
                };
                counter.set(value)
            })?
            .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?
        } else {
            counter.set_checked(self.mutation_check(caller), value)?
        };
        out.write_i64(prev);
        out.write_i64(val);
        Ok(())
    }

    pub(super) fn handle_counter_cas(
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
        let expected = r.read_i64()?;
        let new_value = r.read_i64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Counter,
            Opcode::CounterCas,
        )?;
        let PrimitiveBody::Counter(ref counter) = entry.body else {
            unreachable!();
        };

        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::CounterCas, flags, payload)?;
            let mut rr = BinReader::new(&resp);
            if let (Ok(_swapped), Ok(cur)) = (rr.read_u8(), rr.read_i64()) {
                counter.apply_cache_value(cur);
            }
            out.write_raw(&resp);
            return Ok(());
        }

        let durable = durable_flag || entry.meta.durable_default;
        let resp = if durable {
            let mut gate = self.durable_gate(ctx, &entry)?;
            entry.pending_applies.wait_empty(self)?;
            match counter.preview_cas(expected, new_value)? {
                CounterCasPreview::Mismatch(cur) => {
                    ctx.observed = true;
                    crate::proto::CounterCasResp {
                        swapped: false,
                        current_value: cur,
                    }
                }
                CounterCasPreview::Match(checked) => {
                    self.ensure_object_logged(ctx, &entry)?;
                    let mut w = BinWriter::with_capacity(24);
                    w.write_u8(WAL_CMD_COUNTER_SET);
                    w.write_u64(object_id);
                    w.write_i64(checked);
                    let (_, val) = self
                        .commit_serial(ctx, &entry, &mut gate, w.as_slice(), move |body| {
                            let PrimitiveBody::Counter(counter) = body else {
                                unreachable!()
                            };
                            counter.set(checked)
                        })?
                        .map_err(|err| entry.logged_counter_error(self.log.is_replicated(), err))?;
                    crate::proto::CounterCasResp {
                        swapped: true,
                        current_value: val,
                    }
                }
            }
        } else {
            counter.cas_checked(self.mutation_check(caller), expected, new_value)?
        };
        out.write_u8(u8::from(resp.swapped));
        out.write_i64(resp.current_value);
        Ok(())
    }
}
