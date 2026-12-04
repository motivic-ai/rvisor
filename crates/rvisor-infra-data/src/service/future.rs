use super::*;

impl DataService {
    // -----------------------------------------------------------------------
    // Future (0x06xx) — ALWAYS durable!
    // -----------------------------------------------------------------------

    pub(super) fn handle_future_resolve(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let write_token = r.read_u128()?;
        let is_error = r.read_bool_u8("is_error")?;
        let error_code = r.read_u32()?;
        let val_slice = r.read_bytes_slice()?;
        r.finish()?;

        if val_slice.len() > MAX_SINGLE_ITEM_PAYLOAD_LEN {
            return Err(DataError::InvalidArgument(format!(
                "FutureResolve payload {} exceeds max single-item size {MAX_SINGLE_ITEM_PAYLOAD_LEN}",
                val_slice.len()
            )));
        }

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureResolve,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp =
                self.forward_object_op(ctx, &entry, Opcode::FutureResolve, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let _gate = self.durable_gate(ctx, &entry)?;
        // Validate token & unresolved state BEFORE spilling blob or mutating/waking waiters!
        fut.validate_resolve(write_token)?;
        let stored = self.spiller.store_slice(val_slice)?;
        let resolved_at_ms = self.clock.now_unix_ms();

        // Futures ALWAYS commit durably through WAL + quorum BEFORE mutating state or waking
        // `await` / `subscribe` waiters!
        self.ensure_object_logged(ctx, &entry)?;
        let mut w = BinWriter::with_capacity(64 + stored.byte_len().min(4096));
        w.write_u8(WAL_CMD_FUTURE_RESOLVE);
        w.write_u64(object_id);
        w.write_u64(resolved_at_ms);
        w.write_u8(u8::from(is_error));
        w.write_u32(error_code);
        self.spiller
            .encode_wal_value(&stored, self.inline_wal_values(), &mut w)?;
        self.commit_wal_bytes(ctx, w.as_slice())?;
        entry
            .pending_applies
            .apply(|| fut.commit_resolve(resolved_at_ms, is_error, error_code, stored));

        out.write_u64(resolved_at_ms);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_future_await(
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
        let read_token = r.read_u128()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureAwait,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp = self.forward_object_op(ctx, &entry, Opcode::FutureAwait, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let resp = fut.await_result(
            read_token,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        if wait_ms > 0 {
            self.recheck_grant(caller)?;
        }
        out.write_u8(u8::from(resp.resolved));
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn handle_future_subscribe(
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
        let read_token = r.read_u128()?;
        let subscriber_id = r.read_str_slice()?;
        let wait_ms = r.read_u32()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureSubscribe,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp =
                self.forward_object_op(ctx, &entry, Opcode::FutureSubscribe, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        // Persist new subscriber registrations BEFORE mutating `subscribers`, then release
        // `durable_gate` BEFORE blocking in `wait_delivery` so `FutureResolve` never deadlocks!
        let (delivery_id, already_acked) = {
            let _gate = self.durable_gate(ctx, &entry)?;
            match fut.plan_subscriber(read_token, subscriber_id)? {
                FutureSubscribePlan::Existing { delivery_id, acked } => {
                    ctx.observed = true;
                    (delivery_id, acked)
                }
                FutureSubscribePlan::New { delivery_id } => {
                    self.ensure_object_logged(ctx, &entry)?;
                    let mut w = BinWriter::with_capacity(32 + subscriber_id.len());
                    w.write_u8(WAL_CMD_FUTURE_SUBSCRIBE);
                    w.write_u64(object_id);
                    w.write_str(subscriber_id);
                    w.write_u64(delivery_id);
                    self.commit_wal_bytes(ctx, w.as_slice())?;
                    if let Err(err) = entry
                        .pending_applies
                        .apply(|| fut.commit_subscriber(subscriber_id.to_owned(), delivery_id))
                    {
                        // Exhausted subscriber ID: deterministic post-commit rejection with no
                        // registration effect.
                        ctx.proposed = false;
                        return Err(err);
                    }
                    (delivery_id, false)
                }
            }
        };

        if already_acked {
            out.write_u8(0);
            out.write_u64(0);
            out.write_u8(0);
            out.write_u32(0);
            out.write_bytes(&[]);
            return Ok(());
        }

        let guard = if wait_ms > 0 {
            self.register_stream_cancel(conn_id, stream_id)
        } else {
            None
        };
        let cancel_ref = guard.as_ref().map(|g| g.flag.as_ref());

        let resp = fut.wait_delivery(
            subscriber_id,
            delivery_id,
            wait_ms,
            &self.spiller,
            &self.shutdown,
            cancel_ref,
        )?;
        if wait_ms > 0 {
            self.recheck_grant(caller)?;
        }
        out.write_u8(u8::from(resp.delivered));
        out.write_u64(resp.delivery_id);
        out.write_u8(u8::from(resp.is_error));
        out.write_u32(resp.error_code);
        out.write_bytes(&resp.payload);
        Ok(())
    }

    pub(super) fn handle_future_ack_notification(
        &self,
        ctx: &mut RequestCtx,
        caller: Caller<'_>,
        flags: u16,
        payload: &[u8],
        out: &mut BinWriter,
    ) -> Result<(), DataError> {
        let mut r = BinReader::new(payload);
        let object_id = r.read_u64()?;
        let delivery_id = r.read_u64()?;
        r.finish()?;

        let entry = self.lookup_object_kind(
            ctx,
            caller,
            object_id,
            ObjectKind::Future,
            Opcode::FutureAckNotification,
        )?;
        if entry.is_remote_global(&self.cfg.region_name) {
            let resp =
                self.forward_object_op(ctx, &entry, Opcode::FutureAckNotification, flags, payload)?;
            out.write_raw(&resp);
            return Ok(());
        }

        let PrimitiveBody::Future(ref fut) = entry.body else {
            unreachable!();
        };
        let _gate = self.durable_gate(ctx, &entry)?;
        let acked = if fut.can_ack_notification(delivery_id) {
            self.ensure_object_logged(ctx, &entry)?;
            let mut w = BinWriter::with_capacity(24);
            w.write_u8(WAL_CMD_FUTURE_ACK);
            w.write_u64(object_id);
            w.write_u64(delivery_id);
            self.commit_wal_bytes(ctx, w.as_slice())?;
            entry
                .pending_applies
                .apply(|| fut.ack_notification(delivery_id))
        } else {
            ctx.observed = true;
            false
        };
        out.write_u8(u8::from(acked));
        Ok(())
    }
}
