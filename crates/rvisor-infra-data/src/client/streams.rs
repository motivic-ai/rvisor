use std::time::Duration;

use crate::error::{DataError, StatusCode};
use crate::proto::{
    BinReader, FLAG_DURABLE, FLAG_STALE_OK, FrameHeader, Opcode, QueueDelivery, QueuePeekEntry,
    QueuePeekResp, QueuePeekState, QueuePutResp, QueueStatsResp, RingAppendResp, RingFetchItem,
    RingFetchResp, RingSeekResp, RingStatsResp, decode_error_payload, read_raw_frame, write_frame,
};

use super::DataClient;

impl DataClient {
    // -----------------------------------------------------------------------
    // Ring
    // -----------------------------------------------------------------------

    pub fn ring_append_batch<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<RingAppendResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::RingAppend, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingAppendResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    /// Encode and queue a `RingAppend` request onto the write buffer without flushing (pipelining).
    pub fn ring_append_batch_pipelined<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<u64, DataError> {
        self.check_drained()?;
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_stream_id();
        let hdr = FrameHeader::request(Opcode::RingAppend, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.io, &hdr, self.req_buf.as_slice())?;
        Ok(sid)
    }

    /// Receive a pipelined `RingAppend` response.
    pub fn recv_ring_append(&mut self) -> Result<RingAppendResp, DataError> {
        self.check_drained()?;
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io("server closed connection".into()));
        };
        let hdr = raw.validate(true)?;
        if hdr.status != StatusCode::Ok {
            self.take_shutdown_notice(hdr.status, hdr.stream_id);
            return Err(decode_error_payload(hdr.status, &self.resp_buf));
        }
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingAppendResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn ring_fetch(
        &mut self,
        object_id: u64,
        reader_id: &str,
        from_seq: u64,
        max_items: u32,
        max_bytes: u32,
        wait_ms: u32,
    ) -> Result<RingFetchResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(reader_id);
        self.req_buf.write_u64(from_seq);
        self.req_buf.write_u32(max_items);
        self.req_buf.write_u32(max_bytes);
        self.req_buf.write_u32(wait_ms);
        self.call_unary(Opcode::RingFetch, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let next_seq = r.read_u64()?;
        let tail_seq = r.read_u64()?;
        let count = r.read_checked_count(12)?;
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let payload = r.read_bytes_vec()?;
            items.push(RingFetchItem { seq, payload });
        }
        r.finish()?;
        Ok(RingFetchResp {
            next_seq,
            tail_seq,
            items,
        })
    }

    pub fn ring_seek(
        &mut self,
        object_id: u64,
        reader_id: &str,
        target_seq: u64,
    ) -> Result<RingSeekResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(reader_id);
        self.req_buf.write_u64(target_seq);
        self.call_unary(Opcode::RingSeek, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingSeekResp {
            new_cursor: r.read_u64()?,
            earliest_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn ring_stats(&mut self, object_id: u64) -> Result<RingStatsResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::RingStats, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = RingStatsResp {
            earliest_seq: r.read_u64()?,
            tail_seq: r.read_u64()?,
            len: r.read_u64()?,
            total_bytes: r.read_u64()?,
            capacity: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    // -----------------------------------------------------------------------
    // Queue
    // -----------------------------------------------------------------------

    pub fn queue_put_batch<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<QueuePutResp, DataError> {
        self.queue_put_batch_with_max_wait(object_id, items, 0, durable)
    }

    pub fn queue_put_batch_with_max_wait<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        max_wait_ms: u64,
        durable: bool,
    ) -> Result<QueuePutResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(max_wait_ms);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueuePut, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueuePutResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            backlog: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn queue_put_batch_pipelined<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        durable: bool,
    ) -> Result<u64, DataError> {
        self.queue_put_batch_pipelined_with_max_wait(object_id, items, 0, durable)
    }

    pub fn queue_put_batch_pipelined_with_max_wait<B: AsRef<[u8]>>(
        &mut self,
        object_id: u64,
        items: &[B],
        max_wait_ms: u64,
        durable: bool,
    ) -> Result<u64, DataError> {
        self.check_drained()?;
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u64(max_wait_ms);
        self.req_buf.write_u32(items.len() as u32);
        for item in items {
            self.req_buf.write_bytes(item.as_ref());
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        let sid = self.alloc_stream_id();
        let hdr = FrameHeader::request(Opcode::QueuePut, flags, sid, self.req_buf.len() as u32);
        write_frame(&mut self.io, &hdr, self.req_buf.as_slice())?;
        Ok(sid)
    }

    pub fn recv_queue_put(&mut self) -> Result<QueuePutResp, DataError> {
        self.check_drained()?;
        let Some(raw) = read_raw_frame(&mut self.io, &mut self.resp_buf)? else {
            return Err(DataError::Io("server closed connection".into()));
        };
        let hdr = raw.validate(true)?;
        if hdr.status != StatusCode::Ok {
            self.take_shutdown_notice(hdr.status, hdr.stream_id);
            return Err(decode_error_payload(hdr.status, &self.resp_buf));
        }
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueuePutResp {
            first_seq: r.read_u64()?,
            last_seq: r.read_u64()?,
            backlog: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.queue_get_with_durability(
            object_id,
            consumer_id,
            max_items,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get_with_durability(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        durable: bool,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.queue_get_with_budget(
            object_id,
            consumer_id,
            max_items,
            wait_ms,
            visibility_timeout_ms,
            auto_ack,
            durable,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn queue_get_with_budget(
        &mut self,
        object_id: u64,
        consumer_id: &str,
        max_items: u32,
        wait_ms: u32,
        visibility_timeout_ms: u64,
        auto_ack: bool,
        durable: bool,
        max_bytes: Option<u32>,
    ) -> Result<Vec<QueueDelivery>, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_str(consumer_id);
        self.req_buf.write_u32(max_items);
        self.req_buf.write_u32(wait_ms);
        self.req_buf.write_u64(visibility_timeout_ms);
        self.req_buf.write_u8(u8::from(auto_ack));
        if let Some(budget) = max_bytes {
            self.req_buf.write_u32(budget);
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueueGet, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let count = r.read_checked_count(24)?;
        let mut out = Vec::with_capacity(count);
        for _ in 0..count {
            let delivery_id = r.read_u64()?;
            let seq = r.read_u64()?;
            let attempts = r.read_u32()?;
            let payload = r.read_bytes_vec()?;
            out.push(QueueDelivery {
                delivery_id,
                seq,
                attempts,
                payload,
            });
        }
        r.finish()?;
        Ok(out)
    }

    pub fn queue_ack(
        &mut self,
        object_id: u64,
        delivery_ids: &[u64],
        durable: bool,
    ) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(delivery_ids.len() as u32);
        for &d in delivery_ids {
            self.req_buf.write_u64(d);
        }
        let flags = if durable { FLAG_DURABLE } else { 0 };
        self.call_unary(Opcode::QueueAck, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let acked = r.read_u32()?;
        r.finish()?;
        Ok(acked)
    }

    pub fn queue_nack(&mut self, object_id: u64, delivery_ids: &[u64]) -> Result<u32, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_u32(delivery_ids.len() as u32);
        for &d in delivery_ids {
            self.req_buf.write_u64(d);
        }
        self.call_unary(Opcode::QueueNack, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let requeued = r.read_u32()?;
        r.finish()?;
        Ok(requeued)
    }

    pub fn queue_stats(&mut self, object_id: u64) -> Result<QueueStatsResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.call_unary(Opcode::QueueStats, 0)?;
        let mut r = BinReader::new(&self.resp_buf);
        let resp = QueueStatsResp {
            queued: r.read_u64()?,
            in_flight: r.read_u64()?,
            total_enqueued: r.read_u64()?,
            total_acked: r.read_u64()?,
            total_redelivered: r.read_u64()?,
            single_reader: r.read_bool_u8("single_reader")?,
            oldest_queued_age: r.read_opt_u64()?.map(Duration::from_millis),
            total_expired: r.read_u64()?,
        };
        r.finish()?;
        Ok(resp)
    }

    pub fn queue_peek(
        &mut self,
        object_id: u64,
        after_seq: Option<u64>,
        limit: u32,
        preview_bytes: u32,
        stale_ok: bool,
    ) -> Result<QueuePeekResp, DataError> {
        self.req_buf.clear();
        self.req_buf.write_u64(object_id);
        self.req_buf.write_opt_u64(after_seq);
        self.req_buf.write_u32(limit);
        self.req_buf.write_u32(preview_bytes);
        let flags = if stale_ok { FLAG_STALE_OK } else { 0 };
        self.call_unary(Opcode::QueuePeek, flags)?;
        let mut r = BinReader::new(&self.resp_buf);
        let done = r.read_bool_u8("done")?;
        let queued = r.read_u64()?;
        let in_flight = r.read_u64()?;
        let count = r.read_checked_count(46)?;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let seq = r.read_u64()?;
            let state_raw = r.read_u8()?;
            let state = QueuePeekState::from_u8(state_raw).ok_or_else(|| {
                DataError::InvalidFrame(format!("invalid QueuePeek state {state_raw}"))
            })?;
            let attempts = r.read_u32()?;
            let age_ms = r.read_opt_u64()?;
            let expire_at_ms = r.read_u64()?;
            let visible_at_ms = r.read_u64()?;
            let consumer_id = r.read_string()?;
            let body_len = r.read_u64()?;
            let preview = r.read_bytes_vec()?;
            entries.push(QueuePeekEntry {
                seq,
                state,
                attempts,
                age_ms,
                expire_at_ms,
                visible_at_ms,
                consumer_id,
                body_len,
                preview,
            });
        }
        r.finish()?;
        Ok(QueuePeekResp {
            done,
            queued,
            in_flight,
            entries,
        })
    }
}
