//! The worker a placement names is looked up among the registrations of the job's shard.

#![forbid(unsafe_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, MembershipApiBridge, MultiShardBackend, MultiShardConfig,
    ShardEndpoint,
};
use rvisor_infra_log::raft::{ClusterConfig, RaftConfig, WalDurability};
use rvisor_infra_log::rpc::{
    ControlMessage, WorkerSummary, read_control_frame, write_control_frame,
};
use rvisor_infra_log::{LogServer, ShardLog, SharedShardLog};
use rvisor_infra_membership::{MembershipConfig, MembershipNode};
use rvisor_infra_svid::{
    AttachTicketIssuer, AttachTicketKeyPair, AttachTicketVerifier, AttachTicketVerifyOptions,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobClass, BlobTag, CreateFlags, CreateMode, FrameHeader, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, JoinRequest,
    LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch, PlacementRecord, PreemptionOutcome,
    RECORD_VERSION, TerminateResponse, TerminateStatus, WorkerId, WorkerMessage, pack_shard_id,
};

const TERM: LeaderTerm = LeaderTerm(1);
const WAIT: Duration = Duration::from_secs(5);

fn register(log: &SharedShardLog, identity: &str, listen_addr: SocketAddr) {
    log.register_worker(WorkerSummary {
        worker_id: 1,
        identity: identity.into(),
        spiffe_uri: String::new(),
        listen_addr: listen_addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 16_000,
        free_cpu_millis: 16_000,
        total_memory_mib: 32_768,
        free_memory_mib: 32_768,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
}

fn placed_job(log: &SharedShardLog, worker_id: WorkerId) -> JobId {
    let create = JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Warden,
        shape_class: 0,
        tenant_id: 1,
        request_id: [1; 16],
        manifest_digest: [0; 32],
        spec_digest: [1; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: u64::MAX,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let job = log
        .append_create(Some(TERM), create, 1_700_000_000_000)
        .unwrap()
        .job_id;
    log.append_placement(
        TERM,
        PlacementRecord::assigned(job, worker_id, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
    )
    .unwrap();
    job
}

fn http(addr: SocketAddr, method: &str, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, WAIT).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n\
         Content-Length: 0\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw.split(' ').nth(1).unwrap().parse().unwrap();
    let body = raw.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
    (status, body)
}

fn listener() -> TcpListener {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    listener
}

// Ignore unrelated connections on the shared host and stop after serving the expected request.
fn serve_one(listener: &TcpListener, mut serve: impl FnMut(&mut TcpStream) -> bool) {
    let deadline = Instant::now() + WAIT;
    loop {
        assert!(Instant::now() < deadline, "expected request did not arrive");
        match listener.accept() {
            Ok((mut stream, _)) => {
                stream
                    .set_read_timeout(Some(Duration::from_millis(500)))
                    .unwrap();
                stream.set_write_timeout(Some(WAIT)).unwrap();
                if serve(&mut stream) {
                    return;
                }
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
            Err(e) => panic!("accept: {e}"),
        }
    }
}

fn reply_to_terminate(stream: &mut TcpStream, job: JobId) -> bool {
    let mut frame = vec![0; FrameHeader::WIRE_LEN];
    if stream.read_exact(&mut frame).is_err() {
        return false;
    }
    let Ok(header) = FrameHeader::decode(&frame) else {
        return false;
    };
    frame.resize(frame.len() + header.payload_len as usize, 0);
    if stream
        .read_exact(&mut frame[FrameHeader::WIRE_LEN..])
        .is_err()
        || !matches!(WorkerMessage::decode_frame(&frame), Ok((_, WorkerMessage::TerminateRequest(req))) if req.job_id == job)
    {
        return false;
    }
    let reply = WorkerMessage::TerminateResponse(TerminateResponse {
        job_id: job,
        status: TerminateStatus::Delivered,
    });
    stream
        .write_all(
            &reply
                .encode_frame_with_version(header.version, header.correlation_id)
                .unwrap(),
        )
        .is_ok()
}

#[test]
fn a_departed_worker_is_not_replaced_by_another_shards_worker_with_its_number() {
    let near = pack_shard_id(3, 0).unwrap();
    let far = pack_shard_id(63, 0).unwrap();
    let near_log = SharedShardLog::new(ShardLog::in_memory(near, TERM));
    let far_log = SharedShardLog::new(ShardLog::in_memory(far, TERM));

    let near_worker = listener();
    register(&near_log, "near", near_worker.local_addr().unwrap());
    let far_worker = listener();
    register(&far_log, "far", far_worker.local_addr().unwrap());
    let job = placed_job(&far_log, 1);

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedMultiShard(vec![(near, near_log), (far, far_log.clone())]),
        )
        .with_worker_rpc_timeout(Duration::from_millis(500)),
    )
    .unwrap();

    thread::scope(|scope| {
        scope.spawn(|| serve_one(&far_worker, |s| reply_to_terminate(s, job)));
        let (status, body) = http(
            api.local_addr(),
            "POST",
            &format!("/v1/sandboxes/{job}/terminate"),
        );
        assert_eq!(status, 200, "{body}");
    });
    far_log.unregister_worker(1);

    for (method, action) in [("POST", "terminate"), ("GET", "logs")] {
        let (status, body) = http(
            api.local_addr(),
            method,
            &format!("/v1/sandboxes/{job}/{action}"),
        );
        assert_eq!(status, 503, "{action}: {body}");
        assert!(body.contains("worker_not_found"), "{action}: {body}");
    }
    assert_eq!(
        near_worker.accept().map(drop).map_err(|e| e.kind()),
        Err(ErrorKind::WouldBlock),
        "nothing is sent to the other shard's worker 1"
    );
}

#[test]
fn membership_collision_does_not_receive_terminate() {
    let other_worker = listener();
    let other_addr = other_worker.local_addr().unwrap();
    let bound = MembershipNode::bind_ephemeral().unwrap();
    let raft = RaftConfig::new(
        1,
        ClusterConfig::voters_only(vec![(1, bound.addr)]),
        WalDurability::InMemory,
        None,
    );
    let node =
        Arc::new(MembershipNode::spawn(MembershipConfig::default(), raft, Some(bound)).unwrap());
    let deadline = Instant::now() + WAIT;
    while !node.is_leader() {
        assert!(Instant::now() < deadline, "no membership leader");
        thread::sleep(Duration::from_millis(5));
    }
    let membership_worker = node
        .join(JoinRequest {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            identity: "membership".into(),
            listen_addr: other_addr.to_string(),
            tunnel_addr: String::new(),
            probe: HostProbe {
                arch: HostArch::X86_64,
                cpu_feature_fingerprint: [0; 32],
                total_memory_mib: 1024,
                total_cpu_millis: 1000,
                has_kvm: false,
                vivid: false,
                vivid_partial_restore: false,
                reclaimable: false,
                reclaim_notice_ms: 0,
                gpu_count: 0,
                kernel_major: 6,
                kernel_minor: 18,
                page_size_bytes: 4096,
                user_va_bits: 47,
                warden_build_digest: [0; 32],
                gpu_topology: rvisor_protocol::GpuTopologySummary::default(),
                gpu_classes: Vec::new(),
                vivid_machine_view_digest: [0; 32],
                vivid_cpu_tags: Vec::new(),
            },
        })
        .unwrap()
        .record;
    assert_eq!(membership_worker.worker_id, 1);
    let bridge = MembershipApiBridge::from_node(node);
    assert_eq!(
        bridge.list_membership_workers().unwrap()[0].listen_addr,
        other_addr.to_string()
    );

    let log = SharedShardLog::new(ShardLog::in_memory(2, TERM));
    let owner = listener();
    register(&log, "owner", owner.local_addr().unwrap());
    let job = placed_job(&log, 1);
    log.unregister_worker(1);
    let api = ApiServer::start(
        ApiConfig::new("127.0.0.1:0".parse().unwrap(), ApiBackend::EmbeddedLog(log))
            .with_membership(bridge)
            .with_worker_rpc_timeout(Duration::from_millis(500)),
    )
    .unwrap();
    let (status, body) = http(
        api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{job}/terminate"),
    );
    let contact = other_worker.accept().map(drop).map_err(|e| e.kind());
    assert_eq!(
        (status, contact),
        (503, Err(ErrorKind::WouldBlock)),
        "{body}"
    );
    assert!(body.contains("worker_not_found"), "{body}");
}

#[test]
fn worker_listing_checks_each_remote_replica() {
    let replica = |shard| {
        let log = SharedShardLog::new(ShardLog::in_memory(shard, TERM));
        let server = LogServer::bind("127.0.0.1:0", log.clone()).unwrap();
        register(&log, "foreign", server.local_addr());
        server
    };
    let first = replica(3);
    let second = replica(4);
    let backend =
        MultiShardBackend::from_remote(MultiShardConfig::new(vec![ShardEndpoint::replicated(
            2,
            vec![first.local_addr(), second.local_addr()],
        )]))
        .unwrap();
    let err = backend.list_workers_for_shard(2).unwrap_err();
    assert!(
        err.message.contains("log serves shard 4, not shard 2"),
        "{err}"
    );
}

#[test]
fn a_reconnected_log_cannot_issue_a_ticket_for_another_shards_worker() {
    for (disconnect_after_ping, next_shard) in [(false, 2), (false, 3), (true, 3)] {
        let owner = listener();
        let other = listener();
        let home = SharedShardLog::new(ShardLog::in_memory(2, TERM));
        register(&home, "owner", owner.local_addr().unwrap());
        let job = placed_job(&home, 1);
        let foreign = SharedShardLog::new(ShardLog::in_memory(3, TERM));
        register(&foreign, "other", other.local_addr().unwrap());
        let next = if next_shard == 2 { &home } else { &foreign };
        let endpoint = listener();

        let key = AttachTicketKeyPair::generate(7).unwrap();
        let verifier = AttachTicketVerifier::new([key.public_key()]);
        let api = ApiServer::start(
            ApiConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                ApiBackend::RemoteLog(endpoint.local_addr().unwrap()),
            )
            .with_attach_ticket_issuer(Arc::new(AttachTicketIssuer::new(key))),
        )
        .unwrap();
        let (status, body) = thread::scope(|scope| {
            let response = scope.spawn(|| {
                http(
                    api.local_addr(),
                    "POST",
                    &format!("/v1/sandboxes/{job}/attach-ticket"),
                )
            });
            serve_one(&endpoint, |stream| {
                reply_to_log_request(stream, &home, &[ControlMessage::QueryJob { job_id: job }])
                    .is_some()
                    && (!disconnect_after_ping
                        || reply_to_log_request(stream, &home, &[ControlMessage::Ping]).is_some())
            });
            serve_one(&endpoint, |stream| {
                match reply_to_log_request(
                    stream,
                    next,
                    &[ControlMessage::Ping, ControlMessage::ListWorkers],
                ) {
                    Some(ControlMessage::Ping) => {
                        // A mismatch closes the connection before ListWorkers.
                        reply_to_log_request(stream, next, &[ControlMessage::ListWorkers]);
                        true
                    }
                    Some(ControlMessage::ListWorkers) => true,
                    _ => false,
                }
            });
            response.join().unwrap()
        });
        let ticket = body
            .split_once(r#""ticket":""#)
            .and_then(|(_, rest)| rest.split_once('"'))
            .map(|(token, _)| token);
        if next_shard == 2 {
            assert_eq!(status, 200, "{body}");
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            verifier
                .verify(
                    ticket.expect("signed ticket"),
                    &AttachTicketVerifyOptions::at(now)
                        .with_job_id(job)
                        .with_target_addr(owner.local_addr().unwrap().to_string()),
                )
                .unwrap();
        } else {
            assert_eq!(
                (status, ticket.is_some()),
                (503, false),
                "disconnected after ping: {disconnect_after_ping}"
            );
            assert!(body.contains("service_unavailable"), "{body}");
        }
        assert_eq!(
            other.accept().map(drop).map_err(|e| e.kind()),
            Err(ErrorKind::WouldBlock)
        );
    }
}

fn reply_to_log_request(
    stream: &mut TcpStream,
    log: &SharedShardLog,
    expected: &[ControlMessage],
) -> Option<ControlMessage> {
    let (header, msg) = read_control_frame(stream).ok()?;
    if !expected.contains(&msg) {
        return None;
    }
    let reply = log.handle_control_message(msg.clone()).ok()?;
    write_control_frame(stream, header.correlation_id, &reply).ok()?;
    Some(msg)
}
