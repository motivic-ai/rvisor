use std::io::{Read, Write};
use std::net::TcpStream;
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::JobState;
use rvisor_infra_scheduler::{SchedulerConfig, SchedulerServer};
use rvisor_protocol::{
    AdmitDecision, Attempt, BlobId, ExitReason, ExitRecord, ExitReport, FRAME_MAGIC, FrameHeader,
    HostArch, JobTier, JoinRequest, PlacementEpoch, RECORD_VERSION, ReadyOutcome, SpawnAdmitReply,
    SpawnReadyEvent, TerminateResponse, TerminateStatus, WorkerMessage,
};

use crate::harness::{
    default_probe, join_worker, make_create, now_unix_ms, read_frame, read_frame_with_hdr,
    send_frame, try_read_frame, wait_for_worker_count,
};

#[test]
fn protocol_rejection_rejoin_superseding_and_stale_exit_ack() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // 1. Incompatible protocol version must be closed cleanly without registering.
    let mut bad_proto = TcpStream::connect(sched.local_addr()).expect("connect");
    bad_proto
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    send_frame(
        &mut bad_proto,
        &WorkerMessage::JoinRequest(JoinRequest {
            min_protocol_version: 99,
            max_protocol_version: 100,
            identity: "future-worker".into(),
            listen_addr: "127.0.0.1:0".into(),
            tunnel_addr: String::new(),
            probe: default_probe(HostArch::Arm64, false),
        }),
        1,
    );
    let mut byte = [0u8; 1];
    assert_eq!(
        bad_proto.read(&mut byte).unwrap_or(0),
        0,
        "incompatible protocol version must close stream cleanly"
    );
    assert_eq!(sched.worker_count(), 0);

    // 2. Same identity re-join assigns strictly newer LeaseTerm and supersedes old connection.
    let (mut old_conn, old_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    let (mut new_conn, new_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(new_join.worker_id, old_join.worker_id);
    assert!(
        new_join.lease_term > old_join.lease_term,
        "re-join must assign strictly newer LeaseTerm"
    );
    old_conn
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let mut scratch = [0u8; 16];
    let _ = old_conn.read(&mut scratch);
    thread::sleep(Duration::from_millis(30));
    assert_eq!(sched.worker_count(), 1);

    // 3. Stale ExitReport on the SAME authenticated worker (obsolete epoch/attempt)
    //    receives ExitAck without disturbing the live placement.
    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0xE1; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut new_conn) {
        WorkerMessage::SpawnBatch(b) => {
            assert_eq!(b.lease_term, new_join.lease_term);
            b.items[0].clone()
        }
        other => panic!("expected SpawnBatch on superseding connection, got {other:?}"),
    };

    let stale_exit = WorkerMessage::ExitReport(ExitReport {
        lease_term: new_join.lease_term,
        record: ExitRecord {
            record_version: RECORD_VERSION,
            job_id,
            reason: ExitReason::Killed,
            worker_id: new_join.worker_id,
            epoch: PlacementEpoch(999),
            attempt: Attempt(99),
            exit_code: 137,
            exited_at_unix_ms: now + 10,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        },
        result: BlobId::ZERO,
    });
    send_frame(&mut new_conn, &stale_exit, 88);
    assert_eq!(
        read_frame(&mut new_conn),
        WorkerMessage::ExitAck {
            job_id,
            attempt: Attempt(99),
            epoch: PlacementEpoch(999),
        },
        "stale-epoch ExitReport from owning worker must still receive ExitAck"
    );

    let live = shared_log.query_job(job_id);
    assert_eq!(live.state, JobState::Placed);
    assert_eq!(live.exit_count, 0);
    assert_eq!(live.placement.unwrap().worker_id, new_join.worker_id);
    assert_eq!(live.placement.unwrap().epoch, item.epoch);

    // 4. Rejoin again while job is live: `terminate_job` must deliver using the newer LeaseTerm!
    let (mut third_conn, third_join) = join_worker(
        sched.local_addr(),
        "rejoin-host",
        default_probe(HostArch::Arm64, false),
    );
    assert_eq!(third_join.worker_id, new_join.worker_id);
    assert!(third_join.lease_term > new_join.lease_term);
    // Wait until the superseding session is published in the worker table.
    let dl = Instant::now() + Duration::from_secs(1);
    while Instant::now() < dl {
        if sched
            .workers()
            .first()
            .is_some_and(|w| w.lease_term == third_join.lease_term)
        {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }

    let expected_lt = third_join.lease_term;
    let term_responder = thread::spawn(move || {
        let (hdr, msg) = read_frame_with_hdr(&mut third_conn);
        match msg {
            WorkerMessage::TerminateRequest(req) => {
                assert_eq!(req.lease_term, expected_lt);
                assert_eq!(req.job_id, job_id);
                assert_eq!(req.epoch, item.epoch);
                send_frame(
                    &mut third_conn,
                    &WorkerMessage::TerminateResponse(TerminateResponse {
                        job_id,
                        status: TerminateStatus::Delivered,
                    }),
                    hdr.correlation_id,
                );
            }
            other => panic!("expected TerminateRequest on rejoined worker, got {other:?}"),
        }
    });
    let resp = sched
        .terminate_job(job_id, 250, Duration::from_secs(2))
        .expect("terminate_job")
        .expect("Some TerminateResponse");
    term_responder.join().unwrap();
    assert_eq!(resp.status, TerminateStatus::Delivered);
}

#[test]
fn cross_worker_spoofed_exit_report_is_rejected() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    let (mut victim, victim_join) = join_worker(
        sched.local_addr(),
        "victim-worker",
        default_probe(HostArch::Arm64, false),
    );
    let (mut attacker, attacker_join) = join_worker(
        sched.local_addr(),
        "attacker-worker",
        default_probe(HostArch::Arm64, false),
    );
    wait_for_worker_count(&sched, 2, Duration::from_secs(1));
    assert!(victim_join.worker_id < attacker_join.worker_id);

    let now = now_unix_ms();
    let job_id = shared_log
        .append_create(
            None,
            make_create([0x61; 16], JobTier::OnDemand, now + 60_000),
            now,
        )
        .expect("create")
        .job_id;
    let item = match read_frame(&mut victim) {
        WorkerMessage::SpawnBatch(b) => b.items[0].clone(),
        other => panic!("expected SpawnBatch on victim, got {other:?}"),
    };
    send_frame(
        &mut victim,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    send_frame(
        &mut victim,
        &WorkerMessage::SpawnReadyEvent(SpawnReadyEvent {
            request_id: item.request_id,
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
            outcome: ReadyOutcome::Ready {
                control_endpoint: "unix:///tmp/victim.sock".into(),
            },
        }),
        3,
    );
    assert!(shared_log.wait_ready(job_id, 2_000).ready);

    // Attacker spoofs an ExitReport claiming victim_join.worker_id and exact (job_id, attempt, epoch).
    send_frame(
        &mut attacker,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: attacker_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Killed,
                worker_id: victim_join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 137,
                exited_at_unix_ms: now + 50,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        99,
    );

    // Attacker must NOT receive ExitAck, and victim's job MUST stay Running with exit_count == 0.
    assert!(
        try_read_frame(&mut attacker, Duration::from_millis(120)).is_none(),
        "spoofed cross-worker ExitReport must not be acked"
    );
    let q = shared_log.query_job(job_id);
    assert_eq!(q.state, JobState::Running);
    assert_eq!(q.exit_count, 0);
    assert_eq!(q.placement.unwrap().worker_id, victim_join.worker_id);

    // Legitimate ExitReport from victim succeeds cleanly.
    send_frame(
        &mut victim,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: victim_join.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id: item.job_id,
                reason: ExitReason::Exited,
                worker_id: victim_join.worker_id,
                epoch: item.epoch,
                attempt: item.attempt,
                exit_code: 0,
                exited_at_unix_ms: now + 100,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            result: BlobId::ZERO,
        }),
        100,
    );
    assert_eq!(
        read_frame(&mut victim),
        WorkerMessage::ExitAck {
            job_id: item.job_id,
            attempt: item.attempt,
            epoch: item.epoch,
        }
    );
    let q2 = shared_log.query_job(job_id);
    assert_eq!(q2.state, JobState::Exited);
    assert_eq!(q2.exit_count, 1);
}

#[test]
fn silent_pre_handshake_and_slowloris_peers_do_not_block_or_hang_shutdown() {
    let mut sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let addr = sched.local_addr();

    // Open several silent TCP peers (0 bytes) and a slowloris peer (partial header only).
    let mut silent_peers = Vec::new();
    for _ in 0..4 {
        silent_peers.push(TcpStream::connect(addr).expect("connect silent peer"));
    }
    let mut slowloris = TcpStream::connect(addr).expect("connect slowloris peer");
    slowloris.write_all(&FRAME_MAGIC).unwrap();
    slowloris.write_all(&[1, 0, 1, 0]).unwrap();

    // Legitimate worker still joins cleanly alongside silent/slowloris peers.
    let (_good_worker, _join) =
        join_worker(addr, "good-peer", default_probe(HostArch::X86_64, false));
    wait_for_worker_count(&sched, 1, Duration::from_secs(1));

    // Shutdown MUST close all open sockets (including silent + slowloris) and join promptly!
    let start = Instant::now();
    sched.shutdown();
    assert!(
        start.elapsed() < Duration::from_millis(500),
        "shutdown hung with silent/slowloris peers: {:?}",
        start.elapsed()
    );
    drop(silent_peers);
    drop(slowloris);
}

#[test]
fn join_tunnel_addr_is_carried_to_summaries_and_invalid_values_are_refused() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");
    let shared_log = sched.shared_log().expect("embedded log").clone();

    // 1. Unparseable, unspecified-IP, and port-0 tunnel_addr values are refused cleanly
    //    without sending JoinResponse or registering the worker.
    for (idx, bad) in [
        "not-a-socket-addr",
        "worker.local:45000",
        "10.0.0.1",
        "0.0.0.0:45000",
        "[::]:45000",
        "[::ffff:0.0.0.0]:45000",
        "10.0.0.1:0",
        "[fd00::1]:0",
    ]
    .into_iter()
    .enumerate()
    {
        let mut s = TcpStream::connect(sched.local_addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        send_frame(
            &mut s,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                identity: format!("bad-tunnel-{idx}"),
                listen_addr: "127.0.0.1:41000".into(),
                tunnel_addr: bad.into(),
                probe: default_probe(HostArch::X86_64, false),
            }),
            1,
        );
        let mut byte = [0u8; 1];
        assert_eq!(
            s.read(&mut byte).unwrap_or(0),
            0,
            "invalid tunnel_addr {bad:?} must close stream without JoinResponse"
        );
        assert_eq!(
            sched.worker_count(),
            0,
            "invalid tunnel_addr {bad:?} must not register a worker"
        );
    }

    // 2. Empty, valid IPv4, and valid IPv6 tunnel_addr values join and propagate into
    //    both scheduler summaries and the log server worker directory.
    let mut conns = Vec::new();
    let expected = [
        ("tunnel-empty", ""),
        ("tunnel-v4", "10.0.0.7:45000"),
        ("tunnel-v6", "[fd00::7]:45000"),
    ];
    for (id, tunnel_addr) in expected {
        let mut s = TcpStream::connect(sched.local_addr()).expect("connect");
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        send_frame(
            &mut s,
            &WorkerMessage::JoinRequest(JoinRequest {
                min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
                identity: id.into(),
                listen_addr: "127.0.0.1:41001".into(),
                tunnel_addr: tunnel_addr.into(),
                probe: default_probe(HostArch::X86_64, false),
            }),
            1,
        );
        match read_frame(&mut s) {
            WorkerMessage::JoinResponse(_) => {}
            other => panic!("expected JoinResponse for {id}, got {other:?}"),
        }
        conns.push(s);
    }

    wait_for_worker_count(&sched, 3, Duration::from_secs(2));
    for (id, want) in expected {
        let sched_w = sched
            .workers()
            .into_iter()
            .find(|w| w.identity == id)
            .expect("worker in scheduler summaries");
        assert_eq!(sched_w.tunnel_addr, want);

        let log_w = shared_log
            .list_workers()
            .into_iter()
            .find(|w| w.identity == id)
            .expect("worker in log directory");
        assert_eq!(log_w.tunnel_addr, want);
    }

    drop(conns);
    drop(sched);
}

#[test]
fn join_negotiates_the_current_protocol_version_end_to_end_and_refuses_older_versions() {
    let sched = SchedulerServer::start(SchedulerConfig::embedded_in_memory("127.0.0.1:0"))
        .expect("start scheduler");

    // 1. Hand-crafted old-layout JoinRequest frames at versions 1..=4 (no tunnel_addr)
    //    must be closed cleanly at header decode without registering any worker.
    let mut old_payload = Vec::new();
    old_payload.extend_from_slice(&1u16.to_le_bytes());
    old_payload.extend_from_slice(&3u16.to_le_bytes());
    old_payload.extend_from_slice(&(4u16).to_le_bytes());
    old_payload.extend_from_slice(b"oldw");
    old_payload.extend_from_slice(&(11u16).to_le_bytes());
    old_payload.extend_from_slice(b"127.0.0.1:0");
    old_payload.push(HostArch::X86_64 as u8);
    old_payload.extend_from_slice(&[0x33; 32]);
    old_payload.extend_from_slice(&8192u32.to_le_bytes());
    old_payload.extend_from_slice(&4000u32.to_le_bytes());
    old_payload.push(1);
    old_payload.push(0);
    old_payload.extend_from_slice(&0u32.to_le_bytes());
    old_payload.extend_from_slice(&0u16.to_le_bytes());
    old_payload.extend_from_slice(&6u16.to_le_bytes());
    old_payload.extend_from_slice(&18u16.to_le_bytes());
    old_payload.extend_from_slice(&4096u32.to_le_bytes());
    old_payload.push(47);
    old_payload.extend_from_slice(&[0x44; 32]);

    for old_ver in 1u16..rvisor_protocol::PROTOCOL_VERSION {
        let mut payload = old_payload.clone();
        if old_ver == 4 {
            payload.extend_from_slice(&0u16.to_le_bytes());
        }
        let hdr = FrameHeader {
            version: old_ver,
            msg_type: 1,
            payload_len: payload.len() as u32,
            correlation_id: 1,
        }
        .encode();
        let mut stream = TcpStream::connect(sched.local_addr()).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let _ = stream.write_all(&hdr);
        let _ = stream.write_all(&payload);
        let mut b = [0u8; 1];
        assert_eq!(
            stream.read(&mut b).unwrap_or(0),
            0,
            "v{old_ver} JoinRequest must be closed cleanly"
        );
    }
    assert_eq!(sched.worker_count(), 0);

    // 2. A JoinRequest at PROTOCOL_VERSION negotiates that version end to end.
    let mut stream = TcpStream::connect(sched.local_addr()).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let join = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        max_protocol_version: rvisor_protocol::PROTOCOL_VERSION,
        identity: "current-worker".into(),
        listen_addr: "127.0.0.1:0".into(),
        tunnel_addr: String::new(),
        probe: default_probe(HostArch::X86_64, false),
    });
    let frame = join
        .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, 42)
        .expect("encode join");
    let req_hdr = FrameHeader::decode(&frame).expect("decode req hdr");
    assert_eq!(req_hdr.version, rvisor_protocol::PROTOCOL_VERSION);
    stream.write_all(&frame).expect("send join");

    let mut resp_hdr_buf = [0u8; FrameHeader::WIRE_LEN];
    stream
        .read_exact(&mut resp_hdr_buf)
        .expect("read JoinResponse header");
    let resp_hdr = FrameHeader::decode(&resp_hdr_buf).expect("decode resp hdr");
    assert_eq!(resp_hdr.version, rvisor_protocol::PROTOCOL_VERSION);
    assert_eq!(resp_hdr.correlation_id, 42);
    let mut full = Vec::with_capacity(FrameHeader::WIRE_LEN + resp_hdr.payload_len as usize);
    full.extend_from_slice(&resp_hdr_buf);
    full.resize(FrameHeader::WIRE_LEN + resp_hdr.payload_len as usize, 0);
    stream
        .read_exact(&mut full[FrameHeader::WIRE_LEN..])
        .expect("read JoinResponse payload");
    match WorkerMessage::decode_frame(&full).expect("decode JoinResponse") {
        (_, WorkerMessage::JoinResponse(resp)) => {
            assert_eq!(
                resp.negotiated_protocol_version,
                rvisor_protocol::PROTOCOL_VERSION
            );
        }
        other => panic!("expected JoinResponse, got {other:?}"),
    }
    wait_for_worker_count(&sched, 1, Duration::from_secs(2));
}
