use std::io::Read;

use mio::net::UnixStream;
use rvisor_protocol::wire::rvdt::{
    DATA_FRAME_MAGIC, DATA_PROTO_VERSION, FLAG_GRANT, FLAG_RESPONSE, FLAG_STREAM_END,
    FRAME_HEADER_LEN, KNOWN_FLAGS_MASK, OP_DICT_SCAN, OP_OPEN_OBJECT, OP_PING, OP_QUEUE_PEEK,
    STATUS_INVALID_FRAME, STATUS_OK, STATUS_UNAUTHORIZED,
};

use super::*;

fn make_request_frame(
    flags: u16,
    opcode: u16,
    status: u16,
    stream_id: u64,
    payload: &[u8],
) -> Vec<u8> {
    let mut frame = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    frame.extend_from_slice(&DATA_FRAME_MAGIC);
    frame.extend_from_slice(&DATA_PROTO_VERSION.to_le_bytes());
    frame.extend_from_slice(&flags.to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&status.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(payload);
    frame
}

fn make_ping_request(flags: u16) -> Vec<u8> {
    make_request_frame(flags, OP_PING, STATUS_OK, 1, &[])
}

fn encode_open_object_payload(namespace: &str, name: &str, kind: u8) -> Vec<u8> {
    let mut buf = Vec::with_capacity(4 + namespace.len() + 4 + name.len() + 1);
    buf.extend_from_slice(&(namespace.len() as u32).to_le_bytes());
    buf.extend_from_slice(namespace.as_bytes());
    buf.extend_from_slice(&(name.len() as u32).to_le_bytes());
    buf.extend_from_slice(name.as_bytes());
    buf.push(kind);
    buf
}

fn make_open_object_ok_reply(stream_id: u64, object_id: u64, kind: u8) -> Vec<u8> {
    let mut payload = Vec::with_capacity(43);
    payload.extend_from_slice(&object_id.to_le_bytes());
    payload.push(0); // created = 0
    payload.push(kind);
    payload.push(0); // consistency
    payload.extend_from_slice(&[0u8; 32]); // read_token + write_token
    make_request_frame(
        FLAG_RESPONSE | FLAG_STREAM_END,
        OP_OPEN_OBJECT,
        STATUS_OK,
        stream_id,
        &payload,
    )
}

#[test]
fn check_upstream_request_rejects_flag_grant_and_unknown_flags() {
    assert_eq!(KNOWN_FLAGS_MASK, 0x003F);
    let scope = ScopeState::new(DataScope::new("tenant-a"));

    assert!(
        UpstreamFrameFilter::check_upstream_request(&scope, &make_ping_request(0)).is_ok(),
        "valid guest request flags must be accepted"
    );

    for rejected_bit in [FLAG_GRANT, 0x0040u16, 0x8000u16] {
        let err_frame =
            UpstreamFrameFilter::check_upstream_request(&scope, &make_ping_request(rejected_bit))
                .expect_err("FLAG_GRANT and unknown flag bits must be rejected on guest requests");
        let status = u16::from_le_bytes([err_frame[10], err_frame[11]]);
        assert_eq!(
            status, STATUS_INVALID_FRAME,
            "flag bit {rejected_bit:#06x} must return STATUS_INVALID_FRAME"
        );
    }
}

#[test]
fn rejects_nonzero_request_status_in_upstream_and_conn_filter() {
    let scope = ScopeState::new(DataScope::new("tenant-a"));
    let bad = make_request_frame(0, OP_PING, STATUS_INVALID_FRAME, 7, &[]);

    let err_frame = UpstreamFrameFilter::check_upstream_request(&scope, &bad)
        .expect_err("non-zero request status must be rejected by UpstreamFrameFilter");
    assert_eq!(
        u16::from_le_bytes([err_frame[10], err_frame[11]]),
        STATUS_INVALID_FRAME
    );

    let (mut client, mut peer) = UnixStream::pair().expect("UnixStream::pair");
    let mut filter = ConnFilter::new(Arc::clone(&scope));
    let (consumed, produced_reply) = filter
        .write(&mut client, &bad)
        .expect("ConnFilter write should synthesize local reply");
    assert_eq!(consumed, bad.len());
    assert!(produced_reply);

    let mut reply = [0u8; 256];
    let n = filter.drain_local_replies_into(&mut reply);
    assert!(n >= FRAME_HEADER_LEN);
    assert_eq!(
        u16::from_le_bytes([reply[10], reply[11]]),
        STATUS_INVALID_FRAME
    );
    assert!(
        matches!(peer.read(&mut [0u8; 16]), Err(e) if e.kind() == std::io::ErrorKind::WouldBlock),
        "rejected frame must not forward bytes upstream"
    );
}

#[test]
fn dict_scan_and_queue_peek_enforce_object_scope() {
    assert_eq!(classify_opcode(OP_DICT_SCAN), OpcodeClass::ObjectIdPrefix);
    assert_eq!(classify_opcode(OP_QUEUE_PEEK), OpcodeClass::ObjectIdPrefix);

    let scope = ScopeState::new(DataScope::new("tenant-a").with_allowed_object(42));

    for op in [OP_DICT_SCAN, OP_QUEUE_PEEK] {
        // Unauthorized object_id rejected in UpstreamFrameFilter.
        let unauth_payload = 99u64.to_le_bytes();
        let unauth = make_request_frame(0, op, STATUS_OK, 10, &unauth_payload);
        let err = UpstreamFrameFilter::check_upstream_request(&scope, &unauth)
            .expect_err("unowned object_id must be rejected");
        assert_eq!(
            u16::from_le_bytes([err[10], err[11]]),
            STATUS_UNAUTHORIZED,
            "opcode 0x{op:04x} for unowned object must return STATUS_UNAUTHORIZED"
        );

        // Authorized object_id accepted in UpstreamFrameFilter.
        let auth_payload = 42u64.to_le_bytes();
        let auth = make_request_frame(0, op, STATUS_OK, 11, &auth_payload);
        let action = UpstreamFrameFilter::check_upstream_request(&scope, &auth)
            .expect("allowed object_id must be accepted");
        assert_eq!(action.target_object_id, 42);

        // Same enforcement in ConnFilter.
        let (mut client, mut peer) = UnixStream::pair().expect("UnixStream::pair");
        let mut filter = ConnFilter::new(Arc::clone(&scope));
        let (_, produced) = filter.write(&mut client, &unauth).expect("write unauth");
        assert!(produced);
        let mut reply = [0u8; 256];
        let n = filter.drain_local_replies_into(&mut reply);
        assert!(n >= FRAME_HEADER_LEN);
        assert_eq!(
            u16::from_le_bytes([reply[10], reply[11]]),
            STATUS_UNAUTHORIZED
        );

        let (_, produced) = filter.write(&mut client, &auth).expect("write auth");
        assert!(!produced);
        let mut forwarded = vec![0u8; auth.len()];
        peer.read_exact(&mut forwarded)
            .expect("authorized frame forwarded");
        assert_eq!(forwarded, auth);
    }
}

#[test]
fn open_object_enforces_namespace_and_captures_object_id_and_lock_kind() {
    assert_eq!(classify_opcode(OP_OPEN_OBJECT), OpcodeClass::OpenObject);

    // 1. Cross-namespace OpenObject rejected in both UpstreamFrameFilter and ConnFilter.
    let scope = ScopeState::new(DataScope::new("tenant-a"));
    let cross_ns = make_request_frame(
        0,
        OP_OPEN_OBJECT,
        STATUS_OK,
        20,
        &encode_open_object_payload("tenant-b", "shared-dict", 0),
    );
    let err = UpstreamFrameFilter::check_upstream_request(&scope, &cross_ns)
        .expect_err("cross-namespace OpenObject must be rejected");
    assert_eq!(u16::from_le_bytes([err[10], err[11]]), STATUS_UNAUTHORIZED);

    // Trailing garbage bytes rejected as STATUS_INVALID_FRAME.
    let mut trailing_payload = encode_open_object_payload("tenant-a", "dict-1", 0);
    trailing_payload.push(0xFF);
    let trailing_frame = make_request_frame(0, OP_OPEN_OBJECT, STATUS_OK, 21, &trailing_payload);
    let err = UpstreamFrameFilter::check_upstream_request(&scope, &trailing_frame)
        .expect_err("OpenObject with trailing bytes must be rejected");
    assert_eq!(u16::from_le_bytes([err[10], err[11]]), STATUS_INVALID_FRAME);

    // 2. Same-namespace OpenObject accepted and captures object_id + resolved lock kind (kind=0).
    let good_req = make_request_frame(
        0,
        OP_OPEN_OBJECT,
        STATUS_OK,
        22,
        &encode_open_object_payload("tenant-a", "rwlock-1", 0),
    );
    let action = UpstreamFrameFilter::check_upstream_request(&scope, &good_req)
        .expect("same-namespace OpenObject must be accepted");
    assert!(!scope.is_object_allowed(777));
    let ok_reply = make_open_object_ok_reply(22, 777, OBJECT_KIND_RWLOCK);
    UpstreamFrameFilter::observe_upstream_reply(&scope, action, &ok_reply);
    assert!(scope.is_object_allowed(777));
    assert_eq!(scope.lock_kind(777), Some(OBJECT_KIND_RWLOCK));

    // 3. Same flow through streaming ConnFilter + RxTracker.
    let conn_scope = ScopeState::new(DataScope::new("tenant-a"));
    let (mut client, mut peer) = UnixStream::pair().expect("UnixStream::pair");
    let mut filter = ConnFilter::new(Arc::clone(&conn_scope));

    // Cross-namespace rejected locally without reaching upstream.
    let (_, produced) = filter.write(&mut client, &cross_ns).expect("write cross");
    assert!(produced);
    let mut reply = [0u8; 256];
    let n = filter.drain_local_replies_into(&mut reply);
    assert!(n >= FRAME_HEADER_LEN);
    assert_eq!(
        u16::from_le_bytes([reply[10], reply[11]]),
        STATUS_UNAUTHORIZED
    );

    // Same-namespace forwarded, then RxTracker captures object_id & lock kind.
    let (_, produced) = filter.write(&mut client, &good_req).expect("write good");
    assert!(!produced);
    let mut forwarded = vec![0u8; good_req.len()];
    peer.read_exact(&mut forwarded)
        .expect("same-namespace OpenObject forwarded");
    assert_eq!(forwarded, good_req);

    assert!(!conn_scope.is_object_allowed(777));
    filter.observe_rx(&ok_reply);
    assert!(conn_scope.is_object_allowed(777));
    assert_eq!(conn_scope.lock_kind(777), Some(OBJECT_KIND_RWLOCK));
}
