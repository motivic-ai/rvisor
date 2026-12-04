//! `RVDT` v2 frame routing, upstream relay forwarding, and error mapping.

use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_RESPONSE, FLAG_STREAM_END, FRAME_HEADER_LEN,
    KNOWN_FLAGS_MASK, MAX_DATA_FRAME_LEN, OP_BLOB_ROOTS, OP_COUNTER_GET, OP_CREATE_OR_OPEN,
    OP_DICT_GET, OP_DICT_KEYS, OP_DICT_LEN, OP_DICT_SCAN, OP_FUTURE_AWAIT, OP_HELLO,
    OP_LIST_OBJECTS, OP_LOCK_CHECK, OP_OBJECT_SCAN, OP_OPEN_OBJECT, OP_PING, OP_QUEUE_ACK,
    OP_QUEUE_GET, OP_QUEUE_NACK, OP_QUEUE_PEEK, OP_QUEUE_PUT, OP_QUEUE_STATS, OP_RING_APPEND,
    OP_RING_FETCH, OP_RING_SEEK, OP_RING_STATS, STATUS_DRAINING, STATUS_FENCING_TOKEN_STALE,
    STATUS_INTERNAL_ERROR, STATUS_INVALID_ARGUMENT, STATUS_NOT_FOUND, STATUS_TIMEOUT,
    STATUS_UNAUTHORIZED,
};

use super::super::error::WardenDataError;
use super::super::scope::{UpstreamFrameFilter, is_object_prefixed_opcode};
use super::conn::{ParsedHeader, RelayConnState};
use super::handlers_queue::{
    handle_queue_ack, handle_queue_get, handle_queue_nack, handle_queue_put,
};
use super::handlers_ring::{
    handle_create_or_open, handle_hello, handle_ping, handle_ring_append, handle_ring_fetch,
    handle_ring_seek,
};
use super::registry::RelayShared;
use super::wire::{RvdtReader, WireResult};
use super::{RVDR_UPSTREAM_OVERHEAD, RVDR_UPSTREAM_REPLY_OVERHEAD};

#[inline]
fn peek_leading_object_id(payload: &[u8]) -> Option<u64> {
    let bytes: [u8; 8] = payload.get(0..8)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

pub(super) fn dispatch_frame(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let op = hdr.opcode;

    match op {
        OP_HELLO => handle_hello(st, shared, hdr, payload),
        OP_PING => handle_ping(st, shared, hdr, payload),
        OP_CREATE_OR_OPEN => handle_create_or_open(st, shared, hdr, payload),
        OP_RING_APPEND => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_append(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_RING_FETCH => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_fetch(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_RING_SEEK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_ring_seek(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_PUT => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_put(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_GET => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_get(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_ACK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_ack(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        OP_QUEUE_NACK => {
            if peek_leading_object_id(payload).is_some_and(RelayShared::is_local_object) {
                handle_queue_nack(st, shared, hdr, payload);
            } else {
                handle_upstream_relay(st, shared, hdr, payload);
            }
        }
        _ => handle_upstream_relay(st, shared, hdr, payload),
    }
}

/// The data service's reads, as `rvisor_worker_data::upstream::is_pure_read_opcode` has them
/// (this crate does not link that one). An unusable answer to a read is a protocol error, not
/// an unknown outcome.
pub(super) const fn is_pure_read_opcode(opcode: u16) -> bool {
    matches!(
        opcode,
        OP_HELLO
            | OP_PING
            | OP_LIST_OBJECTS
            | OP_BLOB_ROOTS
            | OP_OPEN_OBJECT
            | OP_OBJECT_SCAN
            | OP_RING_STATS
            | OP_QUEUE_STATS
            | OP_QUEUE_PEEK
            | OP_DICT_GET
            | OP_DICT_KEYS
            | OP_DICT_LEN
            | OP_DICT_SCAN
            | OP_COUNTER_GET
            | OP_LOCK_CHECK
            | OP_FUTURE_AWAIT
    )
}

pub(super) fn validate_upstream_reply(request: ParsedHeader, reply: &[u8]) -> bool {
    if reply.len() < FRAME_HEADER_LEN {
        return false;
    }
    if reply[0..4] != DATA_FRAME_MAGIC {
        return false;
    }
    let version = u16::from_le_bytes([reply[4], reply[5]]);
    let flags = u16::from_le_bytes([reply[6], reply[7]]);
    let payload_len = u32::from_le_bytes([reply[20], reply[21], reply[22], reply[23]]) as usize;
    let status = u16::from_le_bytes([reply[10], reply[11]]);
    let opcode = u16::from_le_bytes([reply[8], reply[9]]);
    let stream_id = u64::from_le_bytes(reply[12..20].try_into().unwrap());
    let answers_request = opcode == request.opcode && stream_id == request.stream_id;
    let drain_notice = status == STATUS_DRAINING && opcode == OP_PING && stream_id == 0;
    version == DATA_PROTO_VERSION
        && (answers_request || drain_notice)
        && flags & !KNOWN_FLAGS_MASK == 0
        && flags & FLAG_STREAM_END != 0
        && status <= STATUS_FENCING_TOKEN_STALE
        && payload_len <= MAX_DATA_FRAME_LEN as usize
        && (flags & FLAG_RESPONSE) != 0
        && FRAME_HEADER_LEN.checked_add(payload_len) == Some(reply.len())
}

/// Constrain a relayed `QueueGet` request's response payload to what fits in the warden-to-worker
/// shared-memory ring (`worker_max`), appending or clamping the optional trailing `max_bytes: u32`.
fn apply_queue_get_ring_budget(raw_frame: &mut Vec<u8>, payload: &[u8], worker_max: usize) {
    if worker_max == 0 || worker_max >= RVDR_UPSTREAM_REPLY_OVERHEAD + MAX_DATA_FRAME_LEN as usize {
        return;
    }
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> WireResult<Option<u32>> {
        let _object_id = r.get_u64()?;
        let _consumer_id = r.get_str()?;
        let _max_items = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        let _visibility_timeout_ms = r.get_u64()?;
        let _auto_ack = r.get_bool_u8("auto_ack")?;
        let guest_max_bytes = if r.remaining() > 0 {
            Some(r.get_u32()?)
        } else {
            None
        };
        r.expect_eof()?;
        Ok(guest_max_bytes)
    })();
    let Ok(guest_max_bytes) = parsed else {
        return;
    };
    let ring_budget = worker_max
        .saturating_sub(RVDR_UPSTREAM_REPLY_OVERHEAD)
        .min(MAX_DATA_FRAME_LEN as usize)
        .max(1) as u32;
    match guest_max_bytes {
        None => {
            raw_frame.extend_from_slice(&ring_budget.to_le_bytes());
            let new_payload_len = (payload.len() + 4) as u32;
            raw_frame[20..24].copy_from_slice(&new_payload_len.to_le_bytes());
        }
        Some(0) => {
            let start = raw_frame.len() - 4;
            raw_frame[start..].copy_from_slice(&ring_budget.to_le_bytes());
        }
        Some(guest) if guest > ring_budget => {
            let start = raw_frame.len() - 4;
            raw_frame[start..].copy_from_slice(&ring_budget.to_le_bytes());
        }
        Some(_) => {}
    }
}

pub(super) fn handle_upstream_relay(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut raw_frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    raw_frame.extend_from_slice(&hdr.raw_hdr);
    raw_frame.extend_from_slice(payload);

    let (target_object_id, scope_action) = if let Some(ref scope) = shared.scope {
        match UpstreamFrameFilter::check_upstream_request(scope, &raw_frame) {
            Ok(action) => (action.target_object_id, Some(action)),
            Err(err_frame) => {
                st.rx.extend_from_slice(&err_frame);
                return;
            }
        }
    } else {
        let oid = if is_object_prefixed_opcode(hdr.opcode) {
            peek_leading_object_id(payload).unwrap_or(0)
        } else {
            0
        };
        (oid, None)
    };

    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let worker_max = client.worker_max_msg_len() as usize;
    if hdr.opcode == OP_QUEUE_GET {
        apply_queue_get_ring_budget(&mut raw_frame, payload, worker_max);
    }

    if worker_max > 0 && raw_frame.len().saturating_add(RVDR_UPSTREAM_OVERHEAD) > worker_max {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            &format!(
                "upstream RVDT frame ({} bytes) exceeds shared-memory ring max message size ({worker_max} bytes)",
                raw_frame.len()
            ),
        );
        return;
    }

    let reply = match client.upstream_relay(target_object_id, &raw_frame) {
        Ok(bytes) => bytes,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    if !validate_upstream_reply(hdr, &reply) {
        let status = if is_pure_read_opcode(hdr.opcode) {
            STATUS_INVALID_ARGUMENT
        } else {
            STATUS_TIMEOUT
        };
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            status,
            "malformed RVDT reply frame from upstream relay",
        );
        return;
    }

    if let (Some(scope), Some(action)) = (&shared.scope, scope_action) {
        UpstreamFrameFilter::observe_upstream_reply(scope, action, &reply);
    }
    st.rx.extend_from_slice(&reply);
}

/// Handle an error returned by `WardenDataClient` before the guest's request was handed to the
/// daemon: connecting, reconnecting, or opening the object again. Nothing was applied.
///
/// On any transport failure (`Closed`, `TimedOut`, `Io`, `Ring`), immediately tears down the dead
/// `WardenDataClient` (releasing its `RingPair` FDs and shared memory) and marks the connection
/// needing reconnect. Emits a clean `RVDT` error frame so the guest never wedges.
pub(super) fn handle_client_error(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    err: WardenDataError,
) {
    if err.is_transport_error() {
        st.teardown_dead_client(shared);
    }
    push_warden_error(st, hdr, err);
}

/// Handle an error returned by the call that carries the guest's request to the daemon.
///
/// Once the request is on the ring the daemon may have carried it out. Unless the daemon then
/// answered with an error of its own, the guest is told `Timeout`, the status whose outcome is
/// unknown, and the request is not sent again: the ring failed or timed out, or what came back
/// could not be read as the answer. A request that never reached the ring is reported as before.
pub(super) fn handle_call_error(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    err: WardenDataError,
) {
    if !st.client.as_ref().is_some_and(|c| c.answer_lost()) {
        return handle_client_error(st, shared, hdr, err);
    }
    st.teardown_dead_client(shared);
    let msg = format!("worker data relay took the request and its answer was lost: {err}");
    st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_TIMEOUT, &msg);
}

fn push_warden_error(st: &mut RelayConnState, hdr: ParsedHeader, err: WardenDataError) {
    match err {
        WardenDataError::RingLagged {
            requested_seq,
            earliest_seq,
            tail_seq,
        } => {
            st.push_ring_lagged_frame(
                hdr.opcode,
                hdr.stream_id,
                requested_seq,
                earliest_seq,
                tail_seq,
            );
        }
        WardenDataError::InvalidRequest(msg) | WardenDataError::Protocol(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INVALID_ARGUMENT, &msg);
        }
        WardenDataError::NotFound(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_NOT_FOUND, &msg);
        }
        WardenDataError::Unauthorized(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_UNAUTHORIZED, &msg);
        }
        WardenDataError::QueueFull => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INVALID_ARGUMENT,
                "queue is full",
            );
        }
        WardenDataError::MessageTooLarge { len, max } => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INVALID_ARGUMENT,
                &format!("message length {len} exceeds shared-memory ring max {max}"),
            );
        }
        WardenDataError::UpstreamUnavailable(msg) => {
            let status = if msg.contains("no upstream data relay backend is configured") {
                STATUS_INVALID_ARGUMENT
            } else {
                STATUS_INTERNAL_ERROR
            };
            st.push_error_frame(hdr.opcode, hdr.stream_id, status, &msg);
        }
        WardenDataError::UpstreamOutcomeUnknown(msg) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_TIMEOUT, &msg);
        }
        WardenDataError::TimedOut => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_TIMEOUT,
                "worker data relay timed out",
            );
        }
        other => {
            st.push_error_frame(
                hdr.opcode,
                hdr.stream_id,
                STATUS_INTERNAL_ERROR,
                &other.to_string(),
            );
        }
    }
}
