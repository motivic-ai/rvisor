use super::*;

#[test]
fn worker_relay_hybrid_local_shm_and_upstream_mtls_raft() {
    let dir = temp_dir("hybrid-mtls-raft");
    let mut cluster = MtlsRaftCluster::start_3node();
    let relay = cluster.relay();

    let relay_sock = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("WorkerDataDaemon::new")
        .with_upstream_relay(relay as Arc<dyn UpstreamDataRelay>);
    let daemon_handle = daemon.start_unix(&relay_sock).expect("start_unix");

    let guardian_a = Arc::new(LeaseGuardian::new());
    let scope_a = DataScope::new("tenant-a").with_guardian(Arc::clone(&guardian_a));
    let sbx_a = RelaySandbox::new_scoped(&relay_sock, JobId::new(0, 101), scope_a);
    let sbx_b = RelaySandbox::new(&relay_sock, JobId::new(0, 102), Some("tenant-b"));

    let fd_a = sbx_a.open();
    let fd_b = sbx_b.open();

    // -----------------------------------------------------------------------
    // 1. Local ephemeral Ring & Queue execute on zero-hop WorkerDataDaemon shm
    // -----------------------------------------------------------------------
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "tenant-a",
            "local-ring",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let local_ring = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        2,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Queue,
            "tenant-a",
            "local-queue",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let local_queue = decode_create(&body);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::RingAppend,
        0,
        3,
        &encode_ring_append(local_ring.object_id, &[b"shm-msg-0", b"shm-msg-1"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::QueuePut,
        0,
        4,
        &encode_queue_put(local_queue.object_id, &[b"shm-job-0"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let dstats = daemon_handle.stats();
    assert_eq!(
        dstats.local_rings, 1,
        "ephemeral named Ring must stay on local shm fast path"
    );
    assert_eq!(
        dstats.local_queues, 1,
        "ephemeral named Queue must stay on local shm fast path"
    );

    // -----------------------------------------------------------------------
    // 2. Regional Dict (Put/Get/Cas), Counter, Lock (+LeaseGuardian), Future,
    //    Session, and durable Ring all route transparently to mTLS 1.3 Raft!
    // -----------------------------------------------------------------------
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        10,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-a",
            "regional-dict",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let dict_a = decode_create(&body);
    assert_ne!(
        dict_a.object_id, local_ring.object_id,
        "upstream ID must never collide with local shm ID"
    );
    assert_ne!(dict_a.object_id, local_queue.object_id);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        11,
        &encode_dict_put(dict_a.object_id, &[(b"alpha", b"v1")]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        12,
        &encode_dict_get(dict_a.object_id, &[b"alpha"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(decode_dict_get_single(&body), Some(b"v1".to_vec()));

    // DictCas: Absent (tag=0) -> "cas-v1", then Equal (tag=1) "cas-v1" -> "cas-v2".
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictCas,
        0,
        13,
        &encode_dict_cas(dict_a.object_id, b"cas-k", 0, None, Some(b"cas-v1")),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(body[0], 1, "DictCas Absent->cas-v1 must swap");

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictCas,
        0,
        14,
        &encode_dict_cas(
            dict_a.object_id,
            b"cas-k",
            1,
            Some(b"cas-v1"),
            Some(b"cas-v2"),
        ),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(body[0], 1, "DictCas cas-v1->cas-v2 must swap");

    // Counter: Add + Get
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        20,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Counter,
            "tenant-a",
            "regional-ctr",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let ctr_a = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CounterAdd,
        0,
        21,
        &encode_counter_add(ctr_a.object_id, 17),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(i64::from_le_bytes(body[0..8].try_into().unwrap()), 17);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CounterGet,
        0,
        22,
        &encode_counter_get(ctr_a.object_id),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(i64::from_le_bytes(body[0..8].try_into().unwrap()), 17);

    // Lock: Acquire -> verify LeaseGuardian tracked -> Renew -> Release -> verify cleared
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        30,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Lock,
            "tenant-a",
            "regional-lock",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let lock_a = decode_create(&body);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::LockAcquire,
        0,
        31,
        &encode_lock_acquire(lock_a.object_id, "holder-a", LockMode::Exclusive, 10_000, 0),
    );
    assert_eq!(st, StatusCode::Ok);
    let token = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert!(token > 0);
    assert_eq!(
        guardian_a.held_leases().len(),
        1,
        "LeaseGuardian must track lock acquired over WorkerRelayDataFile upstream path"
    );

    // Waiting LockAcquire that expires while held MUST forward status 7 (LockContended) unchanged
    // through WorkerRelayDataFile -> WorkerDataDaemon -> SocketDataUpstreamRelay -> Raft without
    // retrying or modifying LeaseGuardian's tracked lease for holder-a.
    let (st_wait, wait_body) = sbx_a.call(
        fd_a,
        Opcode::LockAcquire,
        0,
        310,
        &encode_lock_acquire(
            lock_a.object_id,
            "holder-waiter",
            LockMode::Exclusive,
            10_000,
            25,
        ),
    );
    assert_eq!(
        st_wait,
        StatusCode::LockContended,
        "expected LockContended (7) forwarded unchanged on wait expiry"
    );
    let wait_cur_tok = u64::from_le_bytes(wait_body[0..8].try_into().unwrap());
    assert_eq!(wait_cur_tok, token);
    assert_eq!(
        guardian_a.held_leases().len(),
        1,
        "LeaseGuardian must not record or drop leases on wait-expired LockContended"
    );

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::LockRenew,
        0,
        32,
        &encode_lock_renew(lock_a.object_id, "holder-a", token, 15_000),
    );
    assert_eq!(st, StatusCode::Ok);
    let renewed_token = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert_eq!(renewed_token, token);
    assert_eq!(guardian_a.held_leases().len(), 1);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::LockRelease,
        0,
        33,
        &encode_lock_release(lock_a.object_id, "holder-a", token),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(
        guardian_a.held_leases().len(),
        0,
        "LeaseGuardian must clear lease after LockRelease"
    );

    // Future: Resolve + Await
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        40,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Future,
            "tenant-a",
            "regional-future",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let fut_a = decode_create(&body);

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::FutureResolve,
        0,
        41,
        &encode_future_resolve(
            fut_a.object_id,
            fut_a.write_token,
            false,
            0,
            b"future-ok-value",
        ),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::FutureAwait,
        0,
        42,
        &encode_future_await(fut_a.object_id, fut_a.read_token, 0),
    );
    assert_eq!(st, StatusCode::Ok);
    let mut r = BinReader::new(&body);
    assert_eq!(r.read_u8().unwrap(), 1); // Resolved
    assert_eq!(r.read_u8().unwrap(), 0); // is_error = false
    assert_eq!(r.read_u32().unwrap(), 0); // error_code = 0
    assert_eq!(r.read_bytes_vec().unwrap(), b"future-ok-value");

    // SessionOpen + SessionHeartbeat + SessionClose
    let mut sess_w = BinWriter::new();
    sess_w.write_u64(10_000);
    sess_w.write_str("tenant-a-sess");
    let (st, body) = sbx_a.call(fd_a, Opcode::OpenSession, 0, 50, sess_w.as_slice());
    assert_eq!(st, StatusCode::Ok);
    let session_id = u64::from_le_bytes(body[0..8].try_into().unwrap());
    assert!(session_id > 0);

    let mut hb_w = BinWriter::new();
    hb_w.write_u64(session_id);
    hb_w.write_u64(10_000);
    let (st, _) = sbx_a.call(fd_a, Opcode::HeartbeatSession, 0, 51, hb_w.as_slice());
    assert_eq!(st, StatusCode::Ok);

    let mut close_w = BinWriter::new();
    close_w.write_u64(session_id);
    let (st, _) = sbx_a.call(fd_a, Opcode::CloseSession, 0, 52, close_w.as_slice());
    assert_eq!(st, StatusCode::Ok);

    // Durable Ring (durable_default=true) MUST route to upstream Raft, NOT local shm!
    let mut dur_ring_req = CreateOrOpenReq::named(ObjectKind::Ring, "tenant-a", "durable-ring");
    dur_ring_req.durable_default = true;
    dur_ring_req.consistency = Consistency::Regional;
    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        60,
        &encode_create(&dur_ring_req),
    );
    assert_eq!(st, StatusCode::Ok);
    let dur_ring = decode_create(&body);
    assert_eq!(
        daemon_handle.stats().local_rings,
        1,
        "durable_default=true Ring must route upstream, not create a local shm ring"
    );

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::RingAppend,
        0,
        61,
        &encode_ring_append(dur_ring.object_id, &[b"dur-0", b"dur-1"]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::RingFetch,
        0,
        62,
        &encode_ring_fetch(dur_ring.object_id, "r-dur", 0, 8),
    );
    assert_eq!(st, StatusCode::Ok);
    let mut r = BinReader::new(&body);
    let _next_seq = r.read_u64().unwrap();
    let _tail_seq = r.read_u64().unwrap();
    let count = r.read_u32().unwrap();
    assert_eq!(count, 2);

    // -----------------------------------------------------------------------
    // 3. Multi-tenant DataScope isolation & admin opcode rejection
    // -----------------------------------------------------------------------
    // tenant-b creates its own Dict
    let (st, body) = sbx_b.call(
        fd_b,
        Opcode::CreateOrOpenObject,
        0,
        70,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "secret-dict",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let dict_b = decode_create(&body);

    // tenant-a cannot open tenant-b's namespace -> Unauthorized
    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::CreateOrOpenObject,
        0,
        71,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "tenant-b",
            "secret-dict",
        )),
    );
    assert_eq!(st, StatusCode::Unauthorized);

    // tenant-a cannot access tenant-b's upstream object_id -> Unauthorized
    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        72,
        &encode_dict_put(dict_b.object_id, &[(b"stolen", b"no")]),
    );
    assert_eq!(st, StatusCode::Unauthorized);

    // Disallowed admin opcode BlobRoots (0x000A) -> Unauthorized
    let (st, _) = sbx_a.call(fd_a, Opcode::BlobRoots, 0, 73, &[]);
    assert_eq!(st, StatusCode::Unauthorized);

    // -----------------------------------------------------------------------
    // 4. Raft leader failover: kill leader, verify DictGet/DictPut survive!
    // -----------------------------------------------------------------------
    let leader_before = cluster
        .wait_for_leader(Duration::from_secs(10), None)
        .expect("leader before kill");
    cluster.stop_node(leader_before);
    let new_leader = cluster
        .wait_for_leader(Duration::from_secs(15), Some(leader_before))
        .expect("new mTLS Raft leader elected after kill");
    assert_ne!(new_leader, leader_before);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        80,
        &encode_dict_get(dict_a.object_id, &[b"cas-k"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(
        decode_dict_get_single(&body),
        Some(b"cas-v2".to_vec()),
        "DictGet must survive mTLS 1.3 Raft leader failover with zero data loss"
    );

    let (st, _) = sbx_a.call(
        fd_a,
        Opcode::DictPut,
        0,
        81,
        &encode_dict_put(dict_a.object_id, &[(b"after-failover", b"ok")]),
    );
    assert_eq!(st, StatusCode::Ok);

    let (st, body) = sbx_a.call(
        fd_a,
        Opcode::DictGet,
        0,
        82,
        &encode_dict_get(dict_a.object_id, &[b"after-failover"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(decode_dict_get_single(&body), Some(b"ok".to_vec()));

    // -----------------------------------------------------------------------
    // 5. M3 clone detachment clears upstream DataScope grants too!
    // -----------------------------------------------------------------------
    assert!(sbx_a.file.scope_grant_counts().0 >= 4);
    let detached = sbx_a.file.detach_for_clone();
    assert_eq!(detached, 1);
    assert_eq!(sbx_a.file.scope_grant_counts(), (0, 0));
    sbx_a.close(fd_a);

    let fd_a_fresh = sbx_a.open();
    let (st, _) = sbx_a.call(
        fd_a_fresh,
        Opcode::DictGet,
        0,
        90,
        &encode_dict_get(dict_a.object_id, &[b"alpha"]),
    );
    assert_eq!(
        st,
        StatusCode::Unauthorized,
        "after detach_for_clone, parent upstream object_id must be unauthorized"
    );

    sbx_a.close(fd_a_fresh);
    sbx_b.close(fd_b);
    daemon_handle.shutdown();
}

#[test]
fn worker_relay_without_upstream_preserves_local_shm_connection() {
    let dir = temp_dir("no-upstream-graceful");
    let relay_sock = dir.path().join("worker-data.sock");
    let daemon = WorkerDataDaemon::new(WorkerDataConfig::default()).expect("daemon");
    let handle = daemon.start_unix(&relay_sock).expect("start_unix");

    let sbx = RelaySandbox::new(&relay_sock, JobId::new(0, 201), Some("local-only"));
    let fd = sbx.open();

    // 1. Local shm Ring works.
    let (st, body) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        1,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Ring,
            "local-only",
            "r1",
        )),
    );
    assert_eq!(st, StatusCode::Ok);
    let ring = decode_create(&body);

    // 2. Dict (requires upstream) returns InvalidArgument WITHOUT breaking RingPair!
    let (st, _) = sbx.call(
        fd,
        Opcode::CreateOrOpenObject,
        0,
        2,
        &encode_create(&CreateOrOpenReq::named(
            ObjectKind::Dict,
            "local-only",
            "d1",
        )),
    );
    assert_eq!(st, StatusCode::InvalidArgument);

    // 3. Subsequent local shm RingAppend on the exact same fd still succeeds!
    let (st, _) = sbx.call(
        fd,
        Opcode::RingAppend,
        0,
        3,
        &encode_ring_append(ring.object_id, &[b"still-alive"]),
    );
    assert_eq!(st, StatusCode::Ok);
    assert_eq!(sbx.file.open_count(), 1);

    sbx.close(fd);
    handle.shutdown();
}

/// A data service for one connection that reads one request and closes without answering.
/// Joins to whether a whole request arrived.
fn spawn_upstream_that_drops_the_answer() -> (SocketAddr, thread::JoinHandle<bool>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind upstream");
    let addr = listener.local_addr().unwrap();
    let upstream = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("primary accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut hdr = [0u8; FRAME_HEADER_LEN];
        if stream.read_exact(&mut hdr).is_err() {
            return false;
        }
        let len = u32::from_le_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]) as usize;
        stream.read_exact(&mut vec![0u8; len]).is_ok()
    });
    (addr, upstream)
}

/// One guest `CounterAdd` through a relay daemon whose upstream is `endpoint`.
fn guest_counter_add_through(
    dir: &tempfile::TempDir,
    tag: &str,
    endpoint: UpstreamEndpoint,
) -> StatusCode {
    let relay = SocketDataUpstreamRelay::new_cluster(vec![endpoint]).expect("relay");
    let sock = dir.path().join(format!("{tag}.sock"));
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("daemon")
        .with_upstream_relay(Arc::new(relay) as Arc<dyn UpstreamDataRelay>)
        .start_unix(&sock)
        .expect("start_unix");
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 301), None);
    let fd = sbx.open();
    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 1, &encode_counter_add(7, 1));
    sbx.close(fd);
    handle.shutdown();
    status
}

#[test]
fn a_guest_write_whose_answer_is_lost_upstream_is_timeout_and_one_never_sent_is_not() {
    let dir = temp_dir("answer-lost");

    let (addr, upstream) = spawn_upstream_that_drops_the_answer();
    let status = guest_counter_add_through(&dir, "lost", UpstreamEndpoint::Tcp(addr.to_string()));
    assert!(
        upstream.join().unwrap(),
        "the request reached the data service"
    );
    assert_eq!(status, StatusCode::Timeout);

    let absent = UpstreamEndpoint::Unix(dir.path().join("no-data-service.sock"));
    let status = guest_counter_add_through(&dir, "unsent", absent);
    assert_eq!(status, StatusCode::InternalError);
}

struct DiesHoldingTheRequest;

impl UpstreamDataRelay for DiesHoldingTheRequest {
    fn forward(&self, _: JobId, _: u64, _: &[u8]) -> Result<Vec<u8>, WorkerDataError> {
        panic!("the relay's session dies holding the request (expected by the test)");
    }
}

#[test]
fn a_guest_write_is_timeout_when_the_relay_dies_holding_it() {
    let dir = temp_dir("relay-dies");
    let sock = dir.path().join("worker-data.sock");
    let handle = WorkerDataDaemon::new(WorkerDataConfig::default())
        .expect("daemon")
        .with_upstream_relay(Arc::new(DiesHoldingTheRequest))
        .start_unix(&sock)
        .expect("start_unix");
    let sbx = RelaySandbox::new(&sock, JobId::new(0, 302), None);
    let fd = sbx.open();
    let add = encode_counter_add(7, 1);

    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 1, &add);
    assert_eq!(
        status,
        StatusCode::Timeout,
        "the relay had the request when its session died"
    );

    // With the relay gone the next request is handed to nobody.
    handle.shutdown();
    let (status, _) = sbx.call(fd, Opcode::CounterAdd, 0, 2, &add);
    assert_eq!(status, StatusCode::InternalError);
    sbx.close(fd);
}
