use super::*;
use rvisor_infra_log::{LogServer, ShardLog};
use rvisor_protocol::{
    AffinityHint, BlobClass, BlobTag, CreateFlags, HashAlgorithm, JobKind, JobTier,
    PreemptionOutcome, RECORD_VERSION,
};
use std::collections::HashSet;

fn dummy_create(tenant_id: ProjectId, req_byte: u8) -> JobCreateRequest {
    let mut req_id = [0u8; 16];
    req_id[0] = req_byte;
    req_id[15] = req_byte.wrapping_mul(17);
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Warden,
        shape_class: 0,
        tenant_id,
        request_id: req_id,
        manifest_digest: [0u8; 32],
        spec_digest: [0xaa; 32],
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
    }
}

#[test]
fn small_tenant_pinned_to_home_shard_and_large_tenant_splits_deterministically() {
    let shard_count = 8;
    let expected_home = home_shard(42, shard_count);

    // Small tenant: every distinct request_id lands on exact same home shard.
    for i in 0..=255u8 {
        let req = dummy_create(42, i);
        assert_eq!(
            route_create(42, &req.request_id, shard_count, TenantQuotaMode::HomeShard),
            expected_home
        );
    }

    // Large tenant: distributes across multiple shards and matches rvisor_infra_log::route_shard.
    let mut seen_shards = HashSet::new();
    for i in 0..=255u8 {
        let req = dummy_create(99, i);
        let s1 = route_create(
            99,
            &req.request_id,
            shard_count,
            TenantQuotaMode::SplitAcrossShards,
        );
        let s2 = route_create(
            99,
            &req.request_id,
            shard_count,
            TenantQuotaMode::SplitAcrossShards,
        );
        assert_eq!(s1, s2, "retry must land on exact same shard");
        assert_eq!(s1, rvisor_infra_log::route_shard(&req, shard_count));
        seen_shards.insert(s1);
    }
    assert!(
        seen_shards.len() >= 6,
        "expected SplitAcrossShards to spread across shards, got {:?}",
        seen_shards
    );

    // Resume always pins to job_id.shard regardless of tenant or request_id.
    let job_id = JobId::new(5, 12345);
    assert_eq!(route_resume(job_id), 5);
    let mut resume_req = dummy_create(42, 7);
    resume_req.flags = CreateFlags::new(
        CreateMode::Resume,
        JobTier::Spot,
        PreemptionOutcome::Stop,
        false,
    );
    resume_req.job_id = job_id;
    assert_eq!(
        route_request(&resume_req, shard_count, TenantQuotaMode::HomeShard),
        5
    );
    assert_eq!(
        route_request(&resume_req, shard_count, TenantQuotaMode::SplitAcrossShards),
        5
    );
}

#[test]
fn transient_leader_error_classification_and_redirect_parsing() {
    assert!(is_transient_leader_error(
        "stale leader term: current=5, got=4"
    ));
    assert!(is_transient_leader_error(
        "future leader term: current=5, got=6"
    ));
    assert!(is_transient_leader_error(
        "NotLeader: redirect=127.0.0.1:41234"
    ));
    assert!(!is_transient_leader_error(
        "job job-0000000000000001 not found"
    ));
    assert!(!is_transient_leader_error(
        "request expired: now=2 > deadline=1"
    ));

    assert_eq!(
        extract_redirect_addr("NotLeader: redirect=127.0.0.1:41234"),
        Some("127.0.0.1:41234".parse().unwrap())
    );
    assert_eq!(
        extract_redirect_addr("not leader (leader=127.0.0.1:5002, term=9)"),
        Some("127.0.0.1:5002".parse().unwrap())
    );
    assert_eq!(extract_redirect_addr("not leader"), None);
}

#[test]
fn batched_submission_coalesces_concurrent_creates_and_redirects_on_not_leader() {
    // Real leader LogServer on shard 0.
    let leader_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(2)));
    let leader_srv = LogServer::bind("127.0.0.1:0", leader_log.clone()).expect("bind leader");
    let leader_addr = leader_srv.local_addr();

    // Mock follower TCP server that replies with NotLeader + redirect=<leader_addr>.
    let follower_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind follower");
    let follower_addr = follower_listener.local_addr().unwrap();
    let stop_follower = Arc::new(AtomicBool::new(false));
    let stop_f = Arc::clone(&stop_follower);
    let follower_thread = thread::spawn(move || {
        let _ = follower_listener.set_nonblocking(true);
        while !stop_f.load(Ordering::Acquire) {
            match follower_listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    while let Ok((hdr, _msg)) = read_control_frame(&mut stream) {
                        let reply = ControlMessage::AppendCreateReply {
                            outcome: None,
                            error: Some(format!("NotLeader: redirect={leader_addr}")),
                        };
                        let _ = rvisor_infra_log::rpc::write_control_frame(
                            &mut stream,
                            hdr.correlation_id,
                            &reply,
                        );
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    // Start pointing at follower first; backend must redirect to leader_addr cleanly!
    let backend = Arc::new(
        MultiShardBackend::from_remote(
            MultiShardConfig::new(vec![ShardEndpoint::replicated(
                0,
                vec![follower_addr, leader_addr],
            )])
            .with_batch_window(Duration::from_millis(10))
            .with_retry_backoff(Duration::from_millis(2)),
        )
        .expect("build multi-shard backend"),
    );

    let mut handles = Vec::new();
    for i in 1..=8u8 {
        let b = Arc::clone(&backend);
        handles.push(thread::spawn(move || {
            b.append_create_routed(dummy_create(1, i), 1000, TenantQuotaMode::HomeShard)
        }));
    }
    let mut job_ids = HashSet::new();
    for h in handles {
        let out = h.join().unwrap().expect("rpc ok").expect("create ok");
        assert_eq!(out.job_id.shard, 0);
        job_ids.insert(out.job_id);
    }
    assert_eq!(job_ids.len(), 8);

    let m = backend.batch_metrics(0).unwrap();
    assert_eq!(m.items_submitted, 8);
    assert!(
        m.leader_retries >= 1,
        "expected leader redirect retry: {m:?}"
    );
    assert!(
        m.batches_submitted < 8,
        "expected concurrent creates to coalesce into batches: {m:?}"
    );

    stop_follower.store(true, Ordering::Release);
    backend.shutdown();
    let _ = follower_thread.join();
}

#[test]
fn stale_idle_connection_reconnects_once_even_with_zero_leader_retries() {
    use rvisor_infra_log::CreateOutcome;
    use std::sync::atomic::AtomicUsize;

    // Mock leader that serves 1 request on connection #1 and then immediately closes
    // connection #1 so the API's pooled idle socket becomes stale (EOF on next use).
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind mock leader");
    let addr = listener.local_addr().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stop_c = Arc::clone(&stop);
    let conn_count = Arc::new(AtomicUsize::new(0));
    let conn_count_c = Arc::clone(&conn_count);
    let srv = thread::spawn(move || {
        let _ = listener.set_nonblocking(true);
        let mut next_seq = 1u64;
        while !stop_c.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let cnum = conn_count_c.fetch_add(1, Ordering::AcqRel) + 1;
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    if let Ok((hdr, _msg)) = read_control_frame(&mut stream) {
                        let seq = next_seq;
                        next_seq += 1;
                        let reply = ControlMessage::AppendCreateReply {
                            outcome: Some(CreateOutcome {
                                job_id: JobId::new(0, seq),
                                log_index: seq,
                                deduplicated: false,
                            }),
                            error: None,
                        };
                        let _ = rvisor_infra_log::rpc::write_control_frame(
                            &mut stream,
                            hdr.correlation_id,
                            &reply,
                        );
                    }
                    if cnum == 1 {
                        // Explicitly drop connection #1 right after replying so the
                        // pooled socket on the client hits stale EOF on request #2!
                        drop(stream);
                    } else {
                        thread::sleep(Duration::from_millis(50));
                    }
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let backend = MultiShardBackend::from_remote(
        MultiShardConfig::new(vec![ShardEndpoint::single(0, addr)])
            .with_batch_window(Duration::from_micros(100))
            .with_max_leader_retries(0),
    )
    .expect("build backend");

    // Request 1 populates idle connection #1.
    let r1 = backend
        .append_create_to_shard(0, dummy_create(1, 1), 1_000)
        .expect("rpc 1 ok")
        .expect("create 1 ok");
    assert_eq!(r1.job_id, JobId::new(0, 1));

    // Give server a moment to close connection #1 so it is stale in the pool.
    thread::sleep(Duration::from_millis(30));

    // Request 2 hits stale idle connection #1 and MUST transparently reconnect ONCE
    // even though max_leader_retries == 0 (M1)!
    let r2 = backend
        .append_create_to_shard(0, dummy_create(1, 2), 1_000)
        .expect("stale idle connection must reconnect once even at max_leader_retries=0")
        .expect("create 2 ok");
    assert_eq!(r2.job_id, JobId::new(0, 2));
    assert!(conn_count.load(Ordering::Acquire) >= 2);

    stop.store(true, Ordering::Release);
    backend.shutdown();
    let _ = srv.join();
}

#[test]
fn job_location_is_refused_when_a_redirect_adds_an_endpoint_during_the_read() {
    let shard: ShardId = 5;
    let serve = || {
        let log = SharedShardLog::new(ShardLog::in_memory(shard, LeaderTerm(1)));
        LogServer::bind("127.0.0.1:0", log).unwrap()
    };
    let (first, second) = (serve(), serve());
    let backend =
        MultiShardBackend::from_remote(MultiShardConfig::new(vec![ShardEndpoint::single(
            shard,
            first.local_addr(),
        )]))
        .unwrap();
    let job = JobId::new(shard, 1);
    assert!(!backend.job_location(job).unwrap().found);

    let ShardClientKind::Remote(replicas) = &backend.shards[&shard].client else {
        panic!("a remote shard");
    };
    let err = replicas
        .read_sole_endpoint(|c| {
            let read = read_job_location(c, job);
            replicas.redirect_to(second.local_addr());
            read
        })
        .unwrap_err();
    assert!(err.message.contains("several log endpoints"), "{err}");
    let err = backend.job_location(job).unwrap_err();
    assert!(err.message.contains("several log endpoints"), "{err}");

    // A redirect back to the first endpoint leaves both known.
    replicas.redirect_to(first.local_addr());
    let err = backend.job_location(job).unwrap_err();
    assert!(err.message.contains("several log endpoints"), "{err}");
}

#[test]
fn dynamic_redirect_pools_are_bounded() {
    let base: SocketAddr = "127.0.0.1:40000".parse().unwrap();
    let replicas = ShardReplicas::new(0, vec![base], Duration::from_secs(1), 1, None);
    for port in 40001u16..40100u16 {
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
        replicas.redirect_to(addr);
    }
    let guard = replicas.pools.lock().unwrap();
    assert!(
        guard.len() <= 1 + MAX_DYNAMIC_REDIRECT_POOLS,
        "redirect pool table grew unbounded: {}",
        guard.len()
    );
}
