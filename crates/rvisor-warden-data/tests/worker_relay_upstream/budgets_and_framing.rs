use super::*;

fn auto_ack_get(id: u64, max_items: u32) -> Vec<u8> {
    auto_ack_get_with_budget(id, max_items, None)
}

fn auto_ack_get_with_budget(id: u64, max_items: u32, max_bytes: Option<u32>) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u64(id);
    w.write_str("reader");
    w.write_u32(max_items);
    w.write_u32(0);
    w.write_u64(0);
    w.write_u8(1);
    if let Some(budget) = max_bytes {
        w.write_u32(budget);
    }
    w.into_vec()
}

fn decode_queue_get_deliveries(body: &[u8]) -> Vec<(u64, u64, u32, Vec<u8>)> {
    let mut r = rvisor_infra_data::BinReader::new(body);
    let count = r.read_u32().unwrap() as usize;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let delivery_id = r.read_u64().unwrap();
        let seq = r.read_u64().unwrap();
        let attempts = r.read_u32().unwrap();
        let payload = r.read_bytes_vec().unwrap();
        out.push((delivery_id, seq, attempts, payload));
    }
    r.finish().unwrap();
    out
}

#[test]
fn relayed_queue_get_honors_ring_budget_and_preserves_oversized_head() {
    let dir = temp_dir("oversize-queue");
    let cluster = MtlsRaftCluster::start_3node();
    let relay = cluster.relay();
    let sock = dir.path().join("consumer.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(relay.clone())
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 303), None);
    let fd = sbx.open();
    let mut create = CreateOrOpenReq::named(ObjectKind::Queue, "ns", "queue");
    create.durable_default = true;
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&create),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;

    // A producer on a larger ring puts a 600,000-byte item that exceeds the default 512 KiB ring.
    let producer_sock = dir.path().join("producer.sock");
    let config = WorkerDataConfig {
        ring_config: rvisor_ring::RingPairConfig::symmetric(
            rvisor_ring::RingConfig::new(4 << 20, 1 << 20).unwrap(),
        ),
        ..Default::default()
    };
    let producer = WorkerDataDaemon::new(config)
        .unwrap()
        .with_upstream_relay(relay)
        .start_unix(&producer_sock)
        .unwrap();
    let writer = RelaySandbox::new(&producer_sock, JobId::new(0, 304), None);
    let wfd = writer.open();
    let oversized = vec![7u8; 600_000];
    assert_eq!(
        writer
            .call(
                wfd,
                Opcode::QueuePut,
                0,
                2,
                &encode_queue_put(id, &[oversized.as_slice()])
            )
            .0,
        StatusCode::Ok
    );

    // Small-ring consumer must get InvalidFrame (definite refusal, NOT Timeout) and leave the
    // oversized auto-acked item intact in the queue.
    let get = auto_ack_get(id, 80);
    assert_eq!(
        sbx.call(fd, Opcode::QueueGet, 0, 3, &get).0,
        StatusCode::InvalidFrame
    );

    // Larger-ring consumer recovers the exact oversized item intact with attempts == 1.
    let (status, body) = writer.call(wfd, Opcode::QueueGet, 0, 4, &get);
    assert_eq!(status, StatusCode::Ok);
    let recovered = decode_queue_get_deliveries(&body);
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].2, 1, "refused get must not increment attempts");
    assert_eq!(recovered[0].3, oversized);

    // 80 x 8 KiB items: a batch QueueGet(max_items=80) over the 512 KiB ring packs as many
    // items as fit per call (63 then 17, not clamped to 1) with zero loss and exact ordering.
    let payloads: Vec<Vec<u8>> = (0u8..80)
        .map(|i| {
            let mut v = vec![42u8; 8192];
            v[0] = i;
            v
        })
        .collect();
    let first_half: Vec<&[u8]> = payloads[..40].iter().map(|v| v.as_slice()).collect();
    let second_half: Vec<&[u8]> = payloads[40..].iter().map(|v| v.as_slice()).collect();
    for (stream, batch) in [
        (5u64, first_half.as_slice()),
        (6u64, second_half.as_slice()),
    ] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueuePut,
                0,
                stream,
                &encode_queue_put(id, batch)
            )
            .0,
            StatusCode::Ok
        );
    }

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 7, &get);
    assert_eq!(status, StatusCode::Ok);
    let first = decode_queue_get_deliveries(&body);
    assert_eq!(
        first.len(),
        63,
        "default 512 KiB ring fits 63 x 8 KiB items (4 + 63*8216 = 517612 <= 524240)"
    );

    // Also verify a tighter guest-supplied max_bytes is preserved (not widened to ring budget).
    let tight = auto_ack_get_with_budget(id, 80, Some(20_000));
    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 8, &tight);
    assert_eq!(status, StatusCode::Ok);
    let middle = decode_queue_get_deliveries(&body);
    assert_eq!(middle.len(), 2, "20,000-byte budget fits 2 x 8 KiB items");

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 9, &get);
    assert_eq!(status, StatusCode::Ok);
    let rest = decode_queue_get_deliveries(&body);
    assert_eq!(rest.len(), 15);

    let drained: Vec<u8> = first
        .into_iter()
        .chain(middle)
        .chain(rest)
        .map(|(_, _, _, p)| p[0])
        .collect();
    let expected: Vec<u8> = (0u8..80).collect();
    assert_eq!(drained, expected);

    let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, 10, &get);
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(body, 0u32.to_le_bytes());

    writer.close(wfd);
    sbx.close(fd);
    producer.shutdown();
    daemon.shutdown();
}

#[test]
fn oversized_executed_upstream_reply_still_reports_timeout() {
    struct OversizedReplyRelay;
    impl UpstreamDataRelay for OversizedReplyRelay {
        fn forward(
            &self,
            _job_id: JobId,
            _object_id: u64,
            request: &[u8],
        ) -> Result<Vec<u8>, WorkerDataError> {
            let opcode = u16::from_le_bytes([request[8], request[9]]);
            let stream_id = u64::from_le_bytes(request[12..20].try_into().unwrap());
            let body = vec![0x5Au8; 600_000];
            let hdr = rvisor_infra_data::FrameHeader::response(
                Opcode::from_u16(opcode).unwrap(),
                StatusCode::Ok,
                stream_id,
                body.len() as u32,
            );
            let mut reply = Vec::with_capacity(FRAME_HEADER_LEN + body.len());
            reply.extend_from_slice(&hdr.encode());
            reply.extend_from_slice(&body);
            Ok(reply)
        }
    }

    let dir = temp_dir("oversize-reply-timeout");
    let sock = dir.path().join("daemon.sock");
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(OversizedReplyRelay))
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 310), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::QueueGet, 0, 1, &auto_ack_get(9, 1));
    assert_eq!(
        status,
        StatusCode::Timeout,
        "defense-in-depth: an already-executed reply larger than the ring is outcome-unknown"
    );
    sbx.close(fd);
    handle.shutdown();
}

#[test]
fn an_unfetchable_ring_entry_is_refused_before_append_and_a_failed_explicit_fetch_preserves_the_cursor()
 {
    let dir = temp_dir("atomic-fetch");
    let sock = dir.path().join("relay.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).unwrap();
    let handle = daemon.start_unix(&sock).unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 305), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "ring")),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            2,
            &encode_ring_append(id, &[b"small"])
        )
        .0,
        StatusCode::Ok
    );
    let oversized = vec![7; 524_248];
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            3,
            &encode_ring_append(id, &[&oversized])
        )
        .0,
        StatusCode::InvalidArgument
    );
    let mut snapshot = daemon.export_state();
    let ring = &mut snapshot.rings[0].state;
    assert_eq!(ring.tail_seq, 1);
    // A ring restored from a worker with a larger frame already holds the entry.
    ring.entries.push(rvisor_worker_data::RingEntry {
        seq: 1,
        payload: oversized,
    });
    ring.tail_seq = 2;
    daemon.import_state(snapshot).unwrap();
    let before = handle.stats().requests_handled;
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingFetch,
            0,
            4,
            &encode_ring_fetch(id, "r", 1, 1)
        )
        .0,
        StatusCode::InvalidArgument
    );
    assert_eq!(handle.stats().requests_handled - before, 1);
    let (status, body) = sbx.call(
        fd,
        Opcode::RingFetch,
        0,
        5,
        &encode_ring_fetch(id, "r", u64::MAX, 1),
    );
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(&body[32..], b"small");
    sbx.close(fd);
    handle.shutdown();
}

/// A live RVDR peer. It holds the session open after the last answer so only
/// the warden can initiate teardown before the test checks its connection count.
fn scripted_daemon(
    socket: &Path,
    mut answer: impl FnMut(rvisor_worker_data::RequestView<'_>, u64, &mut Vec<u8>) + Send + 'static,
) -> (std::sync::mpsc::Sender<()>, thread::JoinHandle<()>) {
    use rvisor_worker_data::proto::*;
    let listener = std::os::unix::net::UnixListener::bind(socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    let (done, stop) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(10);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(err)
                    if err.kind() == std::io::ErrorKind::WouldBlock
                        && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(err) => panic!("daemon accept: {err}"),
            }
        };
        let mut endpoint =
            rvisor_ring::RingPair::send_to_peer(&stream, default_data_ring_pair_config()).unwrap();
        let mut request = Vec::new();
        let mut response = Vec::new();
        while endpoint
            .recv_blocking(&mut request, Some(Duration::from_secs(10)))
            .is_ok()
        {
            let frame = decode_request_view(&request).unwrap();
            let id = frame.header.req_id;
            if matches!(frame.request, RequestView::Hello { .. }) {
                encode_hello_ack_into(
                    &mut response,
                    WORKER_DATA_PROTO_VERSION,
                    id,
                    WORKER_DATA_PROTO_VERSION,
                    endpoint.tx().max_msg_len(),
                )
                .unwrap();
            } else {
                answer(frame.request, id, &mut response);
            }
            endpoint
                .send_blocking(&response, Some(Duration::from_secs(10)))
                .unwrap();
        }
        let _ = stop.recv();
    });
    (done, server)
}

#[test]
fn local_append_with_a_lost_answer_is_timeout_and_tears_down_a_live_malformed_peer() {
    use rvisor_worker_data::proto::*;
    let dir = temp_dir("append-ack");
    let sock = dir.path().join("daemon.sock");
    let ring = Arc::new(rvisor_worker_data::LocalRing::new(64).unwrap());
    let writer = Arc::clone(&ring);
    let (done, server) = scripted_daemon(&sock, move |req, id, out| match req {
        RequestView::RingCreateOrOpen { .. } => {
            encode_ring_opened_into(out, WORKER_DATA_PROTO_VERSION, id, 7, 0, 0, 64).unwrap()
        }
        RequestView::RingAppendBatch { items, .. } => {
            writer.append_batch_slices(items);
            out.clear();
            out.extend_from_slice(b"malformed append acknowledgement");
        }
        other => panic!("unexpected call {other:?}"),
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 306), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Ring, "ns", "r")),
    );
    assert_eq!(status, StatusCode::Ok);
    assert_eq!(
        sbx.call(
            fd,
            Opcode::RingAppend,
            0,
            2,
            &encode_ring_append(decode_create(&body).object_id, &[b"append"])
        )
        .0,
        StatusCode::Timeout
    );
    assert_eq!(
        sbx.file.open_count(),
        0,
        "immediate teardown before another guest call"
    );
    let saved = ring.export_snapshot();
    assert_eq!(saved.tail_seq, 1);
    assert_eq!(saved.entries[0].payload, b"append");
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn a_refused_ack_after_a_successful_claim_is_timeout() {
    use rvisor_worker_data::proto::*;
    let dir = temp_dir("claim-ack");
    let sock = dir.path().join("daemon.sock");
    let mut acknowledgements = 0;
    let (done, server) = scripted_daemon(&sock, move |req, id, out| match req {
        RequestView::QueueCreateOrOpen { .. } => {
            encode_queue_opened_into(out, WORKER_DATA_PROTO_VERSION, id, 7, 1).unwrap()
        }
        RequestView::QueueGet { .. } => encode_queue_deliveries_into(
            out,
            WORKER_DATA_PROTO_VERSION,
            id,
            &[QueueDelivery {
                seq: 0,
                delivery_id: 41,
                attempts: 1,
                payload: vec![17],
            }],
        )
        .unwrap(),
        RequestView::QueueAck { .. } => {
            acknowledgements += 1;
            if acknowledgements == 1 {
                encode_error_into(
                    out,
                    WORKER_DATA_PROTO_VERSION,
                    id,
                    rvisor_worker_data::StatusCode::NotFound,
                    "refused ack",
                )
                .unwrap();
            } else {
                encode_queue_acked_into(out, WORKER_DATA_PROTO_VERSION, id, 0).unwrap();
            }
        }
        other => panic!("unexpected call {other:?}"),
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 307), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q")),
    );
    assert_eq!(status, StatusCode::Ok);
    for stream in [2, 3] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueueGet,
                0,
                stream,
                &auto_ack_get(decode_create(&body).object_id, 1)
            )
            .0,
            StatusCode::Timeout
        );
    }
    assert_eq!(
        sbx.file.open_count(),
        1,
        "an attributed refusal leaves the ring usable"
    );
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}

#[test]
fn local_queue_get_caps_a_large_ring_claim_at_the_guest_frame_limit() {
    let dir = temp_dir("guest-queue-cap");
    let sock = dir.path().join("daemon.sock");
    let config = WorkerDataConfig {
        ring_config: rvisor_ring::RingPairConfig::symmetric(
            rvisor_ring::RingConfig::new(64 << 20, 32 << 20).unwrap(),
        ),
        ..Default::default()
    };
    let daemon = WorkerDataDaemon::new(config)
        .unwrap()
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 308), None);
    let fd = sbx.open();
    let (status, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(ObjectKind::Queue, "ns", "q")),
    );
    assert_eq!(status, StatusCode::Ok);
    let id = decode_create(&body).object_id;
    let item = vec![3; 8 << 20];
    for stream in [2, 3] {
        assert_eq!(
            sbx.call(
                fd,
                Opcode::QueuePut,
                0,
                stream,
                &encode_queue_put(id, &[&item])
            )
            .0,
            StatusCode::Ok
        );
    }
    for stream in [4, 5] {
        let (status, body) = sbx.call(fd, Opcode::QueueGet, 0, stream, &auto_ack_get(id, 2));
        assert_eq!(status, StatusCode::Ok);
        assert_eq!(&body[..4], &1u32.to_le_bytes());
        assert_eq!(&body[28..], &item);
    }
    sbx.close(fd);
    daemon.shutdown();
}

#[test]
fn warden_checks_the_unary_header_before_using_an_upstream_status() {
    struct BadReply;
    impl UpstreamDataRelay for BadReply {
        fn forward(&self, _: JobId, _: u64, request: &[u8]) -> Result<Vec<u8>, WorkerDataError> {
            let mut header =
                RawFrameHeader::decode(request[..FRAME_HEADER_LEN].try_into().unwrap());
            header.flags = rvisor_infra_data::FLAG_RESPONSE | rvisor_infra_data::FLAG_STREAM_END;
            header.payload_len = 0;
            match header.stream_id {
                1 | 2 => header.flags |= 0x8000,
                3 => header.flags &= !rvisor_infra_data::FLAG_STREAM_END,
                4 => header.status = 22,
                5 => header.stream_id = 7,
                6 => header.payload_len = 524_288,
                _ => unreachable!(),
            }
            let mut frame = header.encode().to_vec();
            frame.resize(FRAME_HEADER_LEN + header.payload_len as usize, 0);
            Ok(frame)
        }
    }

    let dir = temp_dir("inner-header");
    let sock = dir.path().join("daemon.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .unwrap()
        .with_upstream_relay(Arc::new(BadReply))
        .start_unix(&sock)
        .unwrap();
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 309), None);
    let fd = sbx.open();
    for stream in [1, 3, 4, 5] {
        assert_eq!(
            sbx.call(fd, Opcode::CounterAdd, 0, stream, &encode_counter_add(7, 1))
                .0,
            StatusCode::Timeout
        );
    }
    for stream in [2, 6] {
        assert_eq!(
            sbx.call(fd, Opcode::CounterGet, 0, stream, &encode_counter_get(7))
                .0,
            StatusCode::InvalidArgument
        );
    }
    sbx.close(fd);
    daemon.shutdown();
}

#[test]
fn a_live_daemons_malformed_rvdr_frame_immediately_releases_the_session() {
    use rvisor_worker_data::proto::*;
    let dir = temp_dir("live-bad-frame");
    let sock = dir.path().join("daemon.sock");
    let (done, server) = scripted_daemon(&sock, |req, id, out| {
        assert!(matches!(req, RequestView::Ping));
        encode_pong_into(out, WORKER_DATA_PROTO_VERSION, id).unwrap();
        out.push(0); // The frame is longer than the declared pong body.
    });
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 310), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::Ping, 0, 1, &17u64.to_le_bytes());
    assert_eq!(status, StatusCode::Timeout);
    assert_eq!(
        sbx.file.open_count(),
        0,
        "the next guest call has not started"
    );
    assert!(!server.is_finished());
    sbx.close(fd);
    done.send(()).unwrap();
    server.join().unwrap();
}
