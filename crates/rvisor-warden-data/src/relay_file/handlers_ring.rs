//! Local shared-memory handlers for `Hello`, `Ping`, `CreateOrOpenObject`, and `Ring` opcodes.

use rvisor_protocol::wire::rvdt::{
    DATA_PROTO_VERSION, FLAG_DURABLE, MAX_DATA_FRAME_LEN, STATUS_INTERNAL_ERROR,
    STATUS_INVALID_ARGUMENT, STATUS_OK, STATUS_TIMEOUT, STATUS_UNAUTHORIZED,
};

use super::super::proto::{MAX_BATCH_ITEMS, MAX_NAME_LEN, SeekTarget};
use super::conn::{ParsedHeader, RelayConnState};
use super::dispatch::{handle_call_error, handle_client_error, handle_upstream_relay};
use super::registry::{LocalObjectKind, RelayShared, TrackedObjectSpec, open_reserved_object};
use super::wire::{RvdtReader, WireResult, append_rvdt_header, canonical_object_key, unix_now_ms};
use super::{OBJECT_KIND_QUEUE, OBJECT_KIND_RING};

struct CreateOrOpenParsed<'a> {
    kind: u8,
    namespace: &'a str,
    name: &'a str,
    session_id: u64,
    consistency: u8,
    durable_default: bool,
    capacity: u64,
    ttl_ms: u64,
}

struct RingFetchParsed<'a> {
    object_id: u64,
    reader_id: &'a str,
    from_seq: u64,
    max_items: u32,
    max_bytes: u32,
}

pub(super) fn handle_hello(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> Result<(u16, u16), (u16, String)> {
        let min_ver = r.get_u16()?;
        let max_ver = r.get_u16()?;
        let _client_name = r.get_str()?;
        r.expect_eof()?;
        Ok((min_ver, max_ver))
    })();
    let (min_ver, max_ver) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if min_ver > max_ver || DATA_PROTO_VERSION < min_ver || DATA_PROTO_VERSION > max_ver {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            &format!("no mutually supported RVDT version in {min_ver}..={max_ver}"),
        );
        return;
    }
    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let max_frame_bytes = st.client.as_ref().map_or(MAX_DATA_FRAME_LEN, |c| {
        let w = c.worker_max_msg_len();
        if w == 0 {
            MAX_DATA_FRAME_LEN
        } else {
            w.min(MAX_DATA_FRAME_LEN)
        }
    });
    let region_name = b"local-shm";
    // negotiated_ver: u16 + region_id: u32 + region_name: str + server_id: u64 + max_frame_bytes: u32
    let body_len = 2 + 4 + (4 + region_name.len()) + 8 + 4;
    append_rvdt_header(
        &mut st.rx,
        hdr.opcode,
        STATUS_OK,
        hdr.stream_id,
        body_len as u32,
    );
    st.rx.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    st.rx.extend_from_slice(&0u32.to_le_bytes());
    st.rx
        .extend_from_slice(&(region_name.len() as u32).to_le_bytes());
    st.rx.extend_from_slice(region_name);
    // Local shm relay has no regional server_id (matching region_id = 0); do not fold or truncate
    // job_id into this u64 — the guest reads the full 80-bit JobId from meta/job_id.
    st.rx.extend_from_slice(&0u64.to_le_bytes());
    st.rx.extend_from_slice(&max_frame_bytes.to_le_bytes());
}

pub(super) fn handle_ping(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let nonce = match (|| -> Result<u64, (u16, String)> {
        let n = r.get_u64()?;
        r.expect_eof()?;
        Ok(n)
    })() {
        Ok(n) => n,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };
    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };
    if let Err(err) = client.ping() {
        handle_call_error(st, shared, hdr, err);
        return;
    }
    let now_ms = unix_now_ms();
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 16);
    st.rx.extend_from_slice(&nonce.to_le_bytes());
    st.rx.extend_from_slice(&now_ms.to_le_bytes());
}

pub(super) fn handle_create_or_open(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<CreateOrOpenParsed<'_>> = (|| {
        let kind = r.get_u8()?;
        let namespace = r.get_str()?;
        let name = r.get_str()?;
        let session_id = r.get_u64()?;
        let consistency = r.get_u8()?;
        let durable_default = r.get_bool_u8("durable_default")?;
        let capacity = r.get_u64()?;
        let _max_bytes = r.get_u64()?;
        let ttl_ms = r.get_u64()?;
        let _obj_flags = r.get_u32()?;
        let _min_val = r.get_opt_i64()?;
        let _max_val = r.get_opt_i64()?;
        let _home_region = r.get_str()?;
        r.expect_eof()?;
        Ok(CreateOrOpenParsed {
            kind,
            namespace,
            name,
            session_id,
            consistency,
            durable_default,
            capacity,
            ttl_ms,
        })
    })();

    let CreateOrOpenParsed {
        kind,
        namespace,
        name,
        session_id,
        consistency,
        durable_default,
        capacity,
        ttl_ms,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    // Route regional / stateful / durable / global / unnamed / session-scoped objects through
    // the upstream relay (`WorkerDataDaemon` -> `SocketDataUpstreamRelay` -> `rvisor-infra-data`),
    // keeping local ephemeral named Ring/Queue on the zero-hop shared-memory fast path.
    let use_local_shm = (hdr.flags & FLAG_DURABLE) == 0
        && matches!(kind, OBJECT_KIND_RING | OBJECT_KIND_QUEUE)
        && !durable_default
        && consistency == 0
        && !name.is_empty()
        && session_id == 0;
    if !use_local_shm {
        handle_upstream_relay(st, shared, hdr, payload);
        return;
    }

    if let Some(pinned_ns) = shared.namespace()
        && namespace != pinned_ns
    {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_UNAUTHORIZED,
            &format!("namespace '{namespace}' is not authorized for this sandbox"),
        );
        return;
    }

    let Ok(cap_u32) = u32::try_from(capacity) else {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "capacity exceeds u32::MAX",
        );
        return;
    };

    // Length-prefixed canonical key so `("a:b", "c")` -> `"3:a:b:c"` and
    // `("a", "b:c")` -> `"1:a:b:c"` can never collide.
    let canonical_key = canonical_object_key(namespace, name);
    if canonical_key.len() > MAX_NAME_LEN {
        st.push_error_frame(
            hdr.opcode,
            hdr.stream_id,
            STATUS_INVALID_ARGUMENT,
            "qualified object name exceeds maximum length",
        );
        return;
    }

    let local_kind = match kind {
        OBJECT_KIND_RING => LocalObjectKind::Ring,
        OBJECT_KIND_QUEUE => LocalObjectKind::Queue,
        _ => unreachable!("filtered by use_local_shm"),
    };

    if let Err(err) = st.ensure_connected(shared) {
        handle_client_error(st, shared, hdr, err);
        return;
    }
    let Some(client) = st.client.as_mut() else {
        st.push_error_frame(hdr.opcode, hdr.stream_id, STATUS_INTERNAL_ERROR, "closed");
        return;
    };

    let spec = TrackedObjectSpec {
        kind: local_kind,
        canonical_key,
        capacity: cap_u32,
        default_visibility_ms: if local_kind == LocalObjectKind::Queue {
            ttl_ms
        } else {
            0
        },
    };
    let (guest_object_id, daemon_object_id, created) =
        match open_reserved_object(&shared.objects, client, spec) {
            Ok(Some(ids)) => ids,
            Ok(None) => {
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_INTERNAL_ERROR,
                    "sandbox tracked object limit reached",
                );
                return;
            }
            Err(err) => {
                handle_call_error(st, shared, hdr, err);
                return;
            }
        };
    st.client_object_ids
        .insert(guest_object_id, daemon_object_id);

    // object_id: u64 + created: u8 + kind: u8 + consistency: u8 + read_token: u128 + write_token: u128
    const RESP_LEN: u32 = 8 + 1 + 1 + 1 + 16 + 16;
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, RESP_LEN);
    st.rx.extend_from_slice(&guest_object_id.to_le_bytes());
    st.rx.push(u8::from(created));
    st.rx.push(kind);
    st.rx.push(0); // Consistency::Regional
    st.rx.extend_from_slice(&0u128.to_le_bytes());
    st.rx.extend_from_slice(&0u128.to_le_bytes());
}

pub(super) fn handle_ring_append(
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
    let parsed: WireResult<(u64, Vec<&[u8]>)> = (|| {
        let object_id = r.get_u64()?;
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
        Ok((object_id, items))
    })();

    let (object_id, items) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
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

    let ack = match client.ring_append_batch(daemon_id, &items) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // first_seq: u64, last_seq: u64, tail_seq: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.first_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.last_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.tail_seq.to_le_bytes());
}

pub(super) fn handle_ring_fetch(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed: WireResult<RingFetchParsed<'_>> = (|| {
        let object_id = r.get_u64()?;
        let reader_id = r.get_str()?;
        let from_seq = r.get_u64()?;
        let max_items = r.get_u32()?;
        let max_bytes = r.get_u32()?;
        let _wait_ms = r.get_u32()?;
        r.expect_eof()?;
        Ok(RingFetchParsed {
            object_id,
            reader_id,
            from_seq,
            max_items,
            max_bytes,
        })
    })();

    let RingFetchParsed {
        object_id,
        reader_id,
        from_seq,
        max_items,
        max_bytes,
    } = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let reader_u64 = match shared.resolve_actor_id(reader_id) {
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

    let frame_start = st.rx.len();
    // Reserve 24-byte RVDT header + next_seq(8) + tail_seq(8) + count(4) = 44 bytes.
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 0);
    let body_start = st.rx.len();
    st.rx.extend_from_slice(&[0u8; 20]);

    let rx = &mut st.rx;
    let fetch_res = client.ring_fetch_from(
        daemon_id,
        reader_u64,
        from_seq,
        max_items,
        max_bytes,
        |seq, item_bytes| {
            rx.extend_from_slice(&seq.to_le_bytes());
            rx.extend_from_slice(&(item_bytes.len() as u32).to_le_bytes());
            rx.extend_from_slice(item_bytes);
        },
    );

    match fetch_res {
        Ok(meta) => {
            let body_len = st.rx.len() - body_start;
            if body_len > MAX_DATA_FRAME_LEN as usize {
                st.rx.truncate(frame_start);
                st.push_error_frame(
                    hdr.opcode,
                    hdr.stream_id,
                    STATUS_TIMEOUT,
                    &format!(
                        "ring fetch response length {body_len} exceeds maximum RVDT frame size {MAX_DATA_FRAME_LEN}"
                    ),
                );
                return;
            }
            st.rx[frame_start + 20..frame_start + 24]
                .copy_from_slice(&(body_len as u32).to_le_bytes());
            st.rx[body_start..body_start + 8].copy_from_slice(&meta.next_seq.to_le_bytes());
            st.rx[body_start + 8..body_start + 16].copy_from_slice(&meta.tail_seq.to_le_bytes());
            st.rx[body_start + 16..body_start + 20]
                .copy_from_slice(&(meta.count as u32).to_le_bytes());
        }
        Err(err) => {
            st.rx.truncate(frame_start);
            handle_call_error(st, shared, hdr, err);
        }
    }
}

pub(super) fn handle_ring_seek(
    st: &mut RelayConnState,
    shared: &RelayShared,
    hdr: ParsedHeader,
    payload: &[u8],
) {
    let mut r = RvdtReader::new(payload);
    let parsed = (|| -> Result<(u64, &str, u64), (u16, String)> {
        let object_id = r.get_u64()?;
        let reader_id = r.get_str()?;
        let target_seq = r.get_u64()?;
        r.expect_eof()?;
        Ok((object_id, reader_id, target_seq))
    })();

    let (object_id, reader_id, target_seq) = match parsed {
        Ok(v) => v,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let spec = match shared.check_and_get_object(object_id, LocalObjectKind::Ring) {
        Ok(s) => s,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let reader_u64 = match shared.resolve_actor_id(reader_id) {
        Ok(id) => id,
        Err((code, msg)) => {
            st.push_error_frame(hdr.opcode, hdr.stream_id, code, &msg);
            return;
        }
    };

    let target = match target_seq {
        u64::MAX => SeekTarget::Tail,
        v if v == u64::MAX - 1 => SeekTarget::Earliest,
        seq => SeekTarget::Exact(seq),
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

    let ack = match client.ring_seek(daemon_id, reader_u64, target) {
        Ok(a) => a,
        Err(err) => {
            handle_call_error(st, shared, hdr, err);
            return;
        }
    };

    // new_cursor: u64, earliest_seq: u64, tail_seq: u64
    append_rvdt_header(&mut st.rx, hdr.opcode, STATUS_OK, hdr.stream_id, 24);
    st.rx.extend_from_slice(&ack.cursor.to_le_bytes());
    st.rx.extend_from_slice(&ack.earliest_seq.to_le_bytes());
    st.rx.extend_from_slice(&ack.tail_seq.to_le_bytes());
}
