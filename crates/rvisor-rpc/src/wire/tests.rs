use super::*;

#[test]
fn protocol_version_is_v2_only() {
    assert_eq!(MIN_PROTOCOL_VERSION, 2);
    assert_eq!(CURRENT_PROTOCOL_VERSION, 2);
    let cfg = ClientConnectConfig::default();
    assert_eq!(cfg.min_version, 2);
    assert_eq!(cfg.max_version, 2);
}

#[test]
fn hello_payload_round_trip_and_rejects_trailing_bytes() {
    let hp = HelloPayload {
        min_version: 2,
        max_version: 2,
        max_message_bytes: DEFAULT_MAX_MSG_BYTES,
        initial_stream_window: DEFAULT_STREAM_WINDOW,
        initial_conn_window: DEFAULT_CONN_WINDOW,
    };
    let encoded = hp.encode();
    assert_eq!(encoded.len(), HelloPayload::WIRE_LEN);
    assert_eq!(HelloPayload::decode(&encoded).unwrap(), hp);

    // Truncated payload rejected.
    let short_err = HelloPayload::decode(&encoded[..HelloPayload::WIRE_LEN - 1]).unwrap_err();
    assert_eq!(short_err.code, StatusCode::InvalidArgument);

    // Trailing byte rejected.
    let mut with_trailing = encoded.clone();
    with_trailing.push(0xAA);
    let trailing_err = HelloPayload::decode(&with_trailing).unwrap_err();
    assert_eq!(trailing_err.code, StatusCode::InvalidArgument);
}

#[test]
fn frame_header_validate_rejects_trailing_bytes_on_fixed_frames() {
    let cap = DEFAULT_MAX_MSG_BYTES as usize;

    // HELLO requires exact HelloPayload::WIRE_LEN (20) bytes.
    let ok_hello = FrameHeader {
        frame_type: FRAME_HELLO,
        flags: 0,
        method_id: 0,
        stream_id: 0,
        payload_len: HelloPayload::WIRE_LEN as u32,
        aux: 0,
    };
    assert!(ok_hello.validate(cap).is_ok());

    let extra_hello = FrameHeader {
        payload_len: (HelloPayload::WIRE_LEN + 1) as u32,
        ..ok_hello
    };
    assert_eq!(
        extra_hello.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    let short_hello = FrameHeader {
        payload_len: (HelloPayload::WIRE_LEN - 1) as u32,
        ..ok_hello
    };
    assert_eq!(
        short_hello.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // PING requires payload_len == 0.
    let ok_ping = FrameHeader {
        frame_type: FRAME_PING,
        flags: 0,
        method_id: 0,
        stream_id: 0,
        payload_len: 0,
        aux: 42,
    };
    assert!(ok_ping.validate(cap).is_ok());
    let extra_ping = FrameHeader {
        payload_len: 1,
        ..ok_ping
    };
    assert_eq!(
        extra_ping.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // WINDOW_UPDATE requires payload_len == 0.
    let ok_wu = FrameHeader {
        frame_type: FRAME_WINDOW_UPDATE,
        flags: 0,
        method_id: 0,
        stream_id: 1,
        payload_len: 0,
        aux: 4096,
    };
    assert!(ok_wu.validate(cap).is_ok());
    let extra_wu = FrameHeader {
        payload_len: 4,
        ..ok_wu
    };
    assert_eq!(
        extra_wu.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // CANCEL requires non-zero stream_id and payload_len == 0.
    let ok_cancel = FrameHeader {
        frame_type: FRAME_CANCEL,
        flags: 0,
        method_id: 0,
        stream_id: 3,
        payload_len: 0,
        aux: StatusCode::Cancelled as u32,
    };
    assert!(ok_cancel.validate(cap).is_ok());
    let extra_cancel = FrameHeader {
        payload_len: 1,
        ..ok_cancel
    };
    assert_eq!(
        extra_cancel.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );

    // GOAWAY requires stream_id == 0 and enforces payload cap.
    let ok_goaway = FrameHeader {
        frame_type: FRAME_GOAWAY,
        flags: 0,
        method_id: 0,
        stream_id: 0,
        payload_len: 0,
        aux: 7,
    };
    assert!(ok_goaway.validate(cap).is_ok());
    let bad_goaway_sid = FrameHeader {
        stream_id: 1,
        ..ok_goaway
    };
    assert_eq!(
        bad_goaway_sid.validate(cap).unwrap_err().code,
        StatusCode::InvalidArgument
    );
    let oversized_goaway = FrameHeader {
        payload_len: (cap + 1) as u32,
        ..ok_goaway
    };
    assert_eq!(
        oversized_goaway.validate(cap).unwrap_err().code,
        StatusCode::ResourceExhausted
    );
}

#[test]
fn end_stream_payload_with_details_rejects_trailing_bytes() {
    let (flags, payload) = encode_end_stream_payload("not found", b"detail-bytes");
    assert_ne!(flags & FLAG_HAS_DETAILS, 0);
    let (msg, details) = decode_end_stream_payload(flags, &payload).unwrap();
    assert_eq!(msg, "not found");
    assert_eq!(details, b"detail-bytes");

    let mut with_trailing = payload.clone();
    with_trailing.push(0xFF);
    let err = decode_end_stream_payload(flags, &with_trailing).unwrap_err();
    assert_eq!(err.code, StatusCode::InvalidArgument);
}

#[test]
fn wire_cursor_finish_rejects_unconsumed_bytes() {
    let mut wb = WireBuf::new();
    wb.put_u32(0x1234_5678);
    let mut bytes = wb.into_vec();

    let mut exact = WireCursor::new(&bytes);
    assert_eq!(exact.read_u32().unwrap(), 0x1234_5678);
    assert!(exact.finish().is_ok());

    bytes.push(0x01);
    let mut trailing = WireCursor::new(&bytes);
    assert_eq!(trailing.read_u32().unwrap(), 0x1234_5678);
    assert_eq!(
        trailing.finish().unwrap_err().code,
        StatusCode::InvalidArgument
    );
}

#[test]
fn out_buf_push_and_consume_resets_cleanly() {
    let mut ob = OutBuf::with_capacity(16);
    assert!(ob.is_empty());
    ob.push_slice(b"hello");
    ob.push_slice(b" world");
    assert_eq!(ob.as_slice(), b"hello world");
    ob.consume(6);
    assert_eq!(ob.as_slice(), b"world");
    ob.consume(5);
    assert!(ob.is_empty());
}
