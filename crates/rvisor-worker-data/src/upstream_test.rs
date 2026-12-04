use super::*;
use std::net::TcpListener;

#[test]
fn flush_failure_after_complete_submission_keeps_the_request_sent() {
    struct LateFailure(Vec<u8>);
    impl Write for LateFailure {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Err(io::Error::other("late flush failure"))
        }
    }
    let mut writer = LateFailure(Vec::new());
    let mut sent = false;
    assert!(submit_request(&mut writer, b"whole frame", &mut sent).is_err());
    assert_eq!(writer.0, b"whole frame");
    assert!(sent, "a failed flush follows complete submission");
    let mut too_small = [0u8; 3];
    let mut sent = false;
    assert!(submit_request(&mut too_small.as_mut_slice(), b"whole frame", &mut sent).is_err());
    assert!(!sent);
}

#[test]
fn ring_fetch_is_not_classified_as_idempotent_read() {
    use rvisor_protocol::wire::rvdt::*;

    assert!(!is_idempotent_read_opcode(OP_RING_FETCH)); // RingFetch advances reader cursor
    assert!(!is_idempotent_read_opcode(OP_RING_SEEK)); // RingSeek mutates reader cursor
    assert!(!is_idempotent_read_opcode(OP_RING_APPEND));
    assert!(!is_idempotent_read_opcode(OP_QUEUE_PUT));
    assert!(!is_idempotent_read_opcode(OP_QUEUE_GET));
    assert!(!is_idempotent_read_opcode(OP_COUNTER_ADD));
    assert!(!is_idempotent_read_opcode(OP_LOCK_ACQUIRE));

    for op in [
        OP_PING,
        OP_OPEN_OBJECT,
        OP_OBJECT_SCAN,
        OP_QUEUE_PEEK,
        OP_DICT_GET,
        OP_DICT_SCAN,
        OP_COUNTER_GET,
    ] {
        assert!(
            is_idempotent_read_opcode(op),
            "opcode 0x{op:04x} must be classified as idempotent read"
        );
        assert!(
            is_pure_read_opcode(op),
            "opcode 0x{op:04x} must be classified as pure read"
        );
    }
}

#[test]
fn mark_avoid_evicts_stale_pooled_connections_for_failed_endpoint_only() {
    let l0 = TcpListener::bind("127.0.0.1:0").unwrap();
    let l1 = TcpListener::bind("127.0.0.1:0").unwrap();
    let a0 = l0.local_addr().unwrap();
    let a1 = l1.local_addr().unwrap();

    let relay = SocketDataUpstreamRelay::new_cluster(vec![
        UpstreamEndpoint::Tcp(a0.to_string()),
        UpstreamEndpoint::Tcp(a1.to_string()),
    ])
    .unwrap();

    for _ in 0..3 {
        let c0 = TcpStream::connect(a0).unwrap();
        let _ = l0.accept().unwrap();
        relay.return_pooled_conn(0, 0, UpstreamConn::PlainTcp(c0));
    }
    let c1 = TcpStream::connect(a1).unwrap();
    let _peer1 = l1.accept().unwrap();
    relay.return_pooled_conn(1, 0, UpstreamConn::PlainTcp(c1));

    assert_eq!(relay.pool.lock().unwrap().len(), 4);
    relay.mark_avoid(0);
    {
        let pool = relay.pool.lock().unwrap();
        assert_eq!(pool.len(), 1);
        assert_eq!(pool[0].endpoint_idx, 1);
    }

    let (epoch, in_flight) = relay.take_pooled_conn(1).unwrap();
    relay.evict_idle_connections();
    relay.return_pooled_conn(1, epoch, in_flight);
    assert_eq!(relay.pool.lock().unwrap().len(), 0);
}

#[test]
fn read_rvdt_response_frame_rejects_missing_response_flag() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut hdr = [0u8; RVDT_HEADER_LEN];
        hdr[0..4].copy_from_slice(&RVDT_MAGIC);
        hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
        // flags = 0 (missing RVDT_FLAG_RESPONSE)
        hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
        hdr[8..10].copy_from_slice(&0x0002u16.to_le_bytes());
        s.write_all(&hdr).unwrap();
    });

    let stream = TcpStream::connect(addr).unwrap();
    let mut conn = UpstreamConn::PlainTcp(stream);
    let err = read_rvdt_response_frame(&mut conn).unwrap_err();
    assert!(matches!(err, FrameExchangeError::Protocol(ref msg) if msg.contains("FLAG_RESPONSE")));
    srv.join().unwrap();
}

#[test]
fn read_rvdt_response_frame_accepts_flag_grant_and_rejects_unknown_flags() {
    assert_eq!(RVDT_KNOWN_FLAGS, 0x003f);

    let send_and_read = |flags: u16| -> Result<Vec<u8>, FrameExchangeError> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut hdr = [0u8; RVDT_HEADER_LEN];
            hdr[0..4].copy_from_slice(&RVDT_MAGIC);
            hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
            hdr[6..8].copy_from_slice(&flags.to_le_bytes());
            hdr[8..10].copy_from_slice(&RVDT_OPCODE_PING.to_le_bytes());
            hdr[12..20].copy_from_slice(&7u64.to_le_bytes());
            s.write_all(&hdr).unwrap();
        });
        let stream = TcpStream::connect(addr).unwrap();
        let mut conn = UpstreamConn::PlainTcp(stream);
        let res = read_rvdt_response_frame(&mut conn);
        srv.join().unwrap();
        res
    };

    let ok = send_and_read(RVDT_FLAG_RESPONSE | RVDT_FLAG_STREAM_END | RVDT_FLAG_GRANT)
        .expect("FLAG_GRANT must be accepted");
    assert_eq!(ok.len(), RVDT_HEADER_LEN);

    for unknown_bit in [0x0040u16, 0x8000u16] {
        let err = send_and_read(RVDT_FLAG_RESPONSE | RVDT_FLAG_STREAM_END | unknown_bit)
            .expect_err("unknown flag bit must be rejected");
        assert!(
            matches!(err, FrameExchangeError::Protocol(ref msg) if msg.contains("invalid unary RVDT response flags")),
            "unexpected error for bit {unknown_bit:#06x}: {err:?}"
        );
    }
}

#[test]
fn validate_rvdt_request_frame_rejects_flag_grant_unknown_flags_and_grant_present() {
    let make_req = |flags: u16, opcode: u16| -> [u8; RVDT_HEADER_LEN] {
        let mut hdr = [0u8; RVDT_HEADER_LEN];
        hdr[0..4].copy_from_slice(&RVDT_MAGIC);
        hdr[4..6].copy_from_slice(&RVDT_VERSION.to_le_bytes());
        hdr[6..8].copy_from_slice(&flags.to_le_bytes());
        hdr[8..10].copy_from_slice(&opcode.to_le_bytes());
        hdr[12..20].copy_from_slice(&1u64.to_le_bytes());
        hdr
    };

    assert_eq!(
        validate_rvdt_request_frame(&make_req(0, RVDT_OPCODE_PING)).unwrap(),
        RVDT_OPCODE_PING
    );
    for bad_flags in [RVDT_FLAG_GRANT, 0x0040u16, 0x8000u16] {
        assert!(
            matches!(
                validate_rvdt_request_frame(&make_req(bad_flags, RVDT_OPCODE_PING)),
                Err(WorkerDataError::Protocol(_))
            ),
            "request flags {bad_flags:#06x} must be rejected"
        );
    }
    assert!(matches!(
        validate_rvdt_request_frame(&make_req(0, RVDT_OPCODE_GRANT_PRESENT)),
        Err(WorkerDataError::Protocol(_))
    ));

    let mut non_zero_status = make_req(0, RVDT_OPCODE_PING);
    non_zero_status[10..12].copy_from_slice(&1u16.to_le_bytes());
    assert!(
        matches!(
            validate_rvdt_request_frame(&non_zero_status),
            Err(WorkerDataError::Protocol(ref msg)) if msg.contains("status 0")
        ),
        "non-zero request status must be rejected"
    );
}
