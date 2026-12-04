//! Local shared-memory handlers for `Queue` opcodes (`QueuePut`, `QueueGet`, `QueueAck`, `QueueNack`).

use std::time::Duration;

use rvisor_protocol::wire::rvdt::{
    FLAG_DURABLE, MAX_DATA_FRAME_LEN, STATUS_INTERNAL_ERROR, STATUS_INVALID_ARGUMENT, STATUS_OK,
    STATUS_TIMEOUT,
};

use super::super::proto::MAX_BATCH_ITEMS;
use super::conn::{ParsedHeader, RelayConnState};
use super::dispatch::{handle_call_error, handle_client_error};
use super::registry::{LocalObjectKind, RelayShared};
use super::wire::{RvdtReader, WireResult, append_rvdt_header};

struct QueueGetParsed<'a> {
    object_id: u64,
    consumer_id: &'a str,
    max_items: u32,
    visibility_timeout_ms: u64,
    auto_ack: bool,
}

pub(super) fn handle_queue_put(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<(u64, u64, Vec<&[u8]>)> = (|| {
        let object_id = r.get_u64()?;
        let max_wait_ms = r.get_u64()?;
        let count = r.get_checked_count(4)?;
        if count > MAX_BATCH_ITEMS {
            return Err((
                STATUS_INVALID_ARGUMENT,
                format!("batch count {count} exceeds maximum {MAX_BATCH_ITEMS}"),
            ));
        }
        let mut items = Vec::with_capacity(count);
        for _ in 0..count {
            items.push(r.get_bytes()?);
        }
        r.expect_eof()?;
        Ok((object_id, max_wait_ms, items))
    })();

    let (object_id, max_wait_ms, items) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if max_wait_ms != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "max_wait_ms is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let ack = match client.queue_put_batch(daemon_id, &items) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    let last_seq = if ack.count == 0 {
        ack.first_seq
    } else {
        ack.first_seq.saturating_add((ack.count as u64) - 1)
    };
    let backlog = ack.depth as u64;

    // first_seq: u64, last_seq: u64, backlog: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.first_seq.to_le_bytes());
    st.rx.extend_from_slice(&last_seq.to_le_bytes());
    st.rx.extend_from_slice(&backlog.to_le_bytes());
}

pub(super) fn handle_queue_get(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<QueueGetParsed<'_>> = (|| {
        let object_id = r.get_u64()?;
        let consumer_id = r.get_str()?;
        let max_items = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        let visibility_timeout_ms = r.get_u64()?;
        let auto_ack = r.get_bool_u8("auto_ack")?;
        let max_bytes = if r.remaining() > 0 { r.get_u32()? } else { 0 };
        r.expect_eof()?;
        if max_bytes != 0 {
            return Err((
                STATUS_INVALID_ARGUMENT,
                "max_bytes is not supported on worker-local shared-memory fast path".into(),
            ));
        }
        Ok(QueueGetParsed {
            object_id,
            consumer_id,
            max_items,
            visibility_timeout_ms,
            auto_ack,
        })
    })();

    let QueueGetParsed {
        object_id,
        consumer_id,
        max_items,
        visibility_timeout_ms,
        auto_ack,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let consumer_u64 = match shared.resolve_actor_id(consumer_id) {
        Ok(id) => id,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let mut deliveries = match client.queue_get(
        daemon_id,
        consumer_u64,
        max_items,
        Duration::from_millis(visibility_timeout_ms),
    ) {
        Ok(d) => d,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // count: u32 + count * (delivery_id: u64, seq: u64, attempts: u32, payload: bytes)
    let mut body_len = 4usize;
    for d in &deliveries {
        body_len += 8 + 8 + 4 + 4 + d.payload.len();
    }
    if body_len > MAX_DATA_FRAME_LEN as usize {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_TIMEOUT,
            "claimed deliveries exceed the guest frame limit",
        );
        return;
    }

    if auto_ack && !deliveries.is_empty() {
        let ids: Vec<u64> = deliveries.iter().map(|d| d.delivery_id).collect();
        match client.queue_ack(daemon_id, &ids) {
            Ok(count) if count as usize == ids.len() => {}
            Ok(_) => {
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    "not all claimed deliveries were acknowledged",
                );
                return;
            }
            Err(err) => {
                // The claim took effect, even if this acknowledgement never reached the ring.
                if client.answer_lost() || err.is_transport_error() {
                    st.teardown_dead_client(shared);
                }
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    &format!("queue claimed deliveries before acknowledgement failed: {err}"),
                );
                return;
            }
        }
        for d in &mut deliveries {
            d.delivery_id = 0;
        }
    }

    append_rvdt_header(
        &mut st.rx,
        hdr.opcode,
        STATUS_OK,
        hdr.stream_id,
        body_len as u32,
    );
    st.rx
        .extend_from_slice(&(deliveries.len() as u32).to_le_bytes());
    for d in &deliveries {
        st.rx.extend_from_slice(&d.delivery_id.to_le_bytes());
        st.rx.extend_from_slice(&d.seq.to_le_bytes());
        st.rx.extend_from_slice(&d.attempts.to_le_bytes());
        st.rx
            .extend_from_slice(&(d.payload.len() as u32).to_le_bytes());
        st.rx.extend_from_slice(&d.payload);
    }
}

pub(super) fn handle_queue_ack(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let (object_id, ids) = match parse_delivery_id_req(payload) {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let acked = match client.queue_ack(daemon_id, &ids) {
        Ok(n) => n,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 4);
    st.rx.extend_from_slice(&acked.to_le_bytes());
}

pub(super) fn handle_queue_nack(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    if (hdr.flags & FLAG_DURABLE) != 0 {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "FLAG_DURABLE is not supported on worker-local shared-memory fast path",
        );
        return;
    }

    let (object_id, ids) = match parse_delivery_id_req(payload) {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Queue) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let daemon_id = match st.resolve_daemon_object_id(shared, object_id, &spec) {
        Ok(id) => id,
        Err(err) => {
            handle_client_error(st, shared, hdr, err);
            return;
        }
    };

    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let requeued = match client.queue_nack(daemon_id, &ids) {
        Ok(n) => n,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 4);
    st.rx.extend_from_slice(&requeued.to_le_bytes());
}

fn parse_delivery_id_req(payload: &[u8]) -> Result<(u64, Vec<u64>), (u16, String)> {
    let mut r = RvdtReader::new(payload);
    let object_id = r.get_u64()?;
    let count = r.get_checked_count(8)?;
    if count > MAX_BATCH_ITEMS {
        return Err((
            STATUS_INVALID_ARGUMENT,
            format!("delivery_id count {count} exceeds maximum {MAX_BATCH_ITEMS}"),
        ));
    }
    let mut ids = Vec::with_capacity(count);
    for _ in 0..count {
        ids.push(r.get_u64()?);
    }
    r.expect_eof()?;
    Ok((object_id, ids))
}
