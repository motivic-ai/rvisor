use super::*;

fn spawn_single_mtls_data_server(
    authority: &TwoLoopAuthority,
    trust_domain: &str,
    server_role: &SvidRole,
    server_region: &str,
) -> (DataServerHandle, SocketAddr) {
    let leaf = issue_leaf(authority, trust_domain, server_role);
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("resolver"));
    let server_cfg = build_mtls_server_config(
        resolver,
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_region(
            trust_domain,
            server_region,
            [SvidRoleKind::Worker, SvidRoleKind::Log],
        ),
    )
    .expect("build_mtls_server_config");

    let svc = Arc::new(DataService::in_memory());
    let handle = DataServer::bind_tcp_tls("127.0.0.1:0", svc, server_cfg)
        .expect("bind_tcp_tls")
        .spawn();
    let addr = tcp_addr(handle.bound_addr());
    (handle, addr)
}

fn encode_mock_not_leader_reply(stream_id: u64, opcode: u16, leader_hint: &str) -> Vec<u8> {
    let mut payload = Vec::new();
    payload.extend_from_slice(&(leader_hint.len() as u32).to_le_bytes());
    payload.extend_from_slice(leader_hint.as_bytes());
    let msg = b"not leader";
    payload.extend_from_slice(&(msg.len() as u32).to_le_bytes());
    payload.extend_from_slice(msg);

    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + payload.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&RVDT_STATUS_NOT_LEADER.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    frame
}

fn encode_mock_draining_reply(stream_id: u64, opcode: u16) -> Vec<u8> {
    let msg = b"draining";
    let mut frame = Vec::with_capacity(RVDT_HEADER_LEN + 4 + msg.len());
    frame.extend_from_slice(&RVDT_MAGIC);
    frame.extend_from_slice(&RVDT_VERSION.to_le_bytes());
    frame.extend_from_slice(&(RVDT_FLAG_RESPONSE | FLAG_STREAM_END).to_le_bytes());
    frame.extend_from_slice(&opcode.to_le_bytes());
    frame.extend_from_slice(&RVDT_STATUS_DRAINING.to_le_bytes());
    frame.extend_from_slice(&stream_id.to_le_bytes());
    frame.extend_from_slice(&(4 + msg.len() as u32).to_le_bytes());
    frame.extend_from_slice(&(msg.len() as u32).to_le_bytes());
    frame.extend_from_slice(msg);
    frame
}

#[test]
fn upstream_relay_security_and_ssrf_and_idempotency() {
    let auth = new_authority(TRUST_DOMAIN);
    let worker_leaf = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-sec"));
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("resolver"));
    let client_tls = build_data_upstream_client_tls(
        worker_resolver,
        auth.trust_bundle_store(),
        TRUST_DOMAIN,
        REGION,
        Some(DEFAULT_DATA_SVID_SHARD),
    )
    .expect("client_tls");
    let sni = parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap();

    // 1. Wrong shard rejected (`shard = "0"` vs expected `"data"`).
    {
        let (srv, addr) = spawn_single_mtls_data_server(
            &auth,
            TRUST_DOMAIN,
            &SvidRole::log(REGION, "0", "n1"),
            REGION,
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni.clone())
                .unwrap();
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(1, 99));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "wrong shard must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 2. Untrusted CA rejected.
    {
        let rogue_auth = new_authority(TRUST_DOMAIN);
        let (srv, addr) = spawn_single_mtls_data_server(
            &rogue_auth,
            TRUST_DOMAIN,
            &SvidRole::log(REGION, DEFAULT_DATA_SVID_SHARD, "n1"),
            REGION,
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni.clone())
                .unwrap();
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(2, 100));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "untrusted CA must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 3. Wrong region rejected (`"eu-west"` vs expected `"us-west"`).
    {
        let (srv, addr) = spawn_single_mtls_data_server(
            &auth,
            TRUST_DOMAIN,
            &SvidRole::log("eu-west", DEFAULT_DATA_SVID_SHARD, "n1"),
            "eu-west",
        );
        let relay =
            SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(addr.to_string())])
                .unwrap()
                .with_handshake_timeout(Duration::from_secs(2))
                .with_failover_timeout(Duration::from_millis(300))
                .with_tls_config(Arc::clone(&client_tls), sni)
                .unwrap();
        let res = relay.forward(JobId::new(0, 1), 0, &build_ping_frame(3, 101));
        assert!(
            matches!(res, Err(WorkerDataError::UpstreamUnavailable(_))),
            "wrong region must be rejected, got {res:?}"
        );
        srv.shutdown();
    }

    // 4. SSRF guard: NotLeader pointing to an unconfigured canary listener MUST NOT connect to it.
    {
        let canary_listener = TcpListener::bind("127.0.0.1:0").expect("bind canary");
        canary_listener.set_nonblocking(true).unwrap();
        let canary_addr = canary_listener.local_addr().unwrap();
        let canary_hits = Arc::new(AtomicUsize::new(0));
        let stop_canary = Arc::new(AtomicBool::new(false));
        let canary_hits_bg = Arc::clone(&canary_hits);
        let stop_canary_bg = Arc::clone(&stop_canary);
        let canary_thread = thread::spawn(move || {
            while !stop_canary_bg.load(Ordering::Relaxed) {
                match canary_listener.accept() {
                    Ok((_s, _)) => {
                        canary_hits_bg.fetch_add(1, Ordering::SeqCst);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let redirect_listener = TcpListener::bind("127.0.0.1:0").expect("bind redirector");
        let redirect_addr = redirect_listener.local_addr().unwrap();
        let canary_hint = canary_addr.to_string();
        let redirect_thread = thread::spawn(move || {
            if let Ok((mut stream, _)) = redirect_listener.accept() {
                while let Ok((opcode, stream_id, _)) = read_one_rvdt_request(&mut stream) {
                    let reply = encode_mock_not_leader_reply(stream_id, opcode, &canary_hint);
                    if stream.write_all(&reply).is_err() {
                        break;
                    }
                }
            }
        });

        let relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Tcp(
            redirect_addr.to_string(),
        )])
        .unwrap()
        .with_max_redirect_hops(2)
        .with_failover_timeout(Duration::from_millis(250));

        let reply = relay
            .forward(JobId::new(0, 1), 0, &build_ping_frame(4, 123))
            .expect("returns NotLeader reply after exhausting hops without dialing canary");
        let (hdr, _) = decode_rvdt_response(&reply);
        assert_eq!(hdr.status, RVDT_STATUS_NOT_LEADER);

        stop_canary.store(true, Ordering::Relaxed);
        let _ = canary_thread.join();
        drop(relay);
        let _ = redirect_thread.join();
        assert_eq!(
            canary_hits.load(Ordering::SeqCst),
            0,
            "SSRF guard failed: relay connected to unconfigured canary listener!"
        );
    }

    // 5. Strict non-idempotent write safety vs idempotent read failover.
    {
        // Endpoint 0: reads one RVDT request and immediately drops the TCP connection without replying.
        let drop_listener = TcpListener::bind("127.0.0.1:0").expect("bind dropper");
        drop_listener.set_nonblocking(true).unwrap();
        let drop_addr = drop_listener.local_addr().unwrap();
        let stop_mocks = Arc::new(AtomicBool::new(false));
        let stop_drop = Arc::clone(&stop_mocks);
        let drop_thread = thread::spawn(move || {
            while !stop_drop.load(Ordering::Relaxed) {
                match drop_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = read_one_rvdt_request(&mut stream);
                        drop(stream); // Drop without replying!
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // Endpoint 1: healthy backup that counts every request it receives and replies Ok.
        let backup_listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
        backup_listener.set_nonblocking(true).unwrap();
        let backup_addr = backup_listener.local_addr().unwrap();
        let backup_requests = Arc::new(AtomicUsize::new(0));
        let backup_requests_bg = Arc::clone(&backup_requests);
        let stop_backup = Arc::clone(&stop_mocks);
        let backup_thread = thread::spawn(move || {
            while !stop_backup.load(Ordering::Relaxed) {
                match backup_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
                        while let Ok((opcode, stream_id, _)) = read_one_rvdt_request(&mut stream) {
                            backup_requests_bg.fetch_add(1, Ordering::SeqCst);
                            let reply = encode_mock_ok_reply(stream_id, opcode, b"ok-backup");
                            if stream.write_all(&reply).is_err() {
                                break;
                            }
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        // 5a. Non-idempotent CounterAdd (0x0401) MUST NOT retry on endpoint 1 after endpoint 0 drops!
        let write_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let write_res =
            write_relay.forward(JobId::new(0, 1), 7, &build_counter_add_frame(10, 7, 1));
        assert!(
            matches!(write_res, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "non-idempotent CounterAdd must fail immediately after post-write drop, got {write_res:?}"
        );
        assert_eq!(
            backup_requests.load(Ordering::SeqCst),
            0,
            "non-idempotent CounterAdd MUST NOT be retried on backup endpoint!"
        );

        // 5b. Idempotent Ping (0x0002) and DictGet (0x0301) DO fail over cleanly to endpoint 1!
        let ping_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let ping_reply = ping_relay
            .forward(JobId::new(0, 1), 0, &build_ping_frame(11, 42))
            .expect("idempotent Ping should fail over to backup");
        let (hdr, body) = decode_rvdt_response(&ping_reply);
        assert_eq!(hdr.status, 0);
        assert_eq!(body, b"ok-backup");
        assert_eq!(backup_requests.load(Ordering::SeqCst), 1);

        let dict_get_relay = SocketDataUpstreamRelay::new_cluster(vec![
            UpstreamEndpoint::Tcp(drop_addr.to_string()),
            UpstreamEndpoint::Tcp(backup_addr.to_string()),
        ])
        .unwrap();
        let get_reply = dict_get_relay
            .forward(JobId::new(0, 1), 7, &build_dict_get_frame(12, 7, b"k"))
            .expect("idempotent DictGet should fail over to backup");
        let (hdr, body) = decode_rvdt_response(&get_reply);
        assert_eq!(hdr.status, 0);
        assert_eq!(body, b"ok-backup");
        assert_eq!(backup_requests.load(Ordering::SeqCst), 2);

        stop_mocks.store(true, Ordering::Relaxed);
        drop(write_relay);
        drop(ping_relay);
        drop(dict_get_relay);
        let _ = drop_thread.join();
        let _ = backup_thread.join();
    }
}

#[test]
fn a_write_whose_answer_is_lost_is_outcome_unknown_and_one_never_sent_is_not() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let relay_to = |endpoint| SocketDataUpstreamRelay::new_cluster(vec![endpoint]).unwrap();

    // The upstream takes the request and closes, or answers with bytes that are no frame.
    for (what, answer) in [
        ("closed", Vec::new()),
        ("no frame", vec![0xAB; RVDT_HEADER_LEN]),
    ] {
        let (addr, requests, upstream) = spawn_upstream_answering(answer);
        let err = relay_to(UpstreamEndpoint::Tcp(addr.to_string()))
            .forward(job, 7, &add)
            .expect_err(what);
        assert!(
            matches!(err, WorkerDataError::UpstreamOutcomeUnknown(_)),
            "{what}: {err:?}"
        );
        assert_eq!(err.to_wire().0, StatusCode::OutcomeUnknown, "{what}");
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}: sent once");
    }

    // Nothing listens, so the request was never written.
    let dir = TempTestDir::new("upstream-absent");
    let err = relay_to(UpstreamEndpoint::Unix(dir.path.join("absent.sock")))
        .forward(job, 7, &add)
        .expect_err("no upstream");
    assert!(
        matches!(err, WorkerDataError::UpstreamUnavailable(_)),
        "{err:?}"
    );
    assert_eq!(err.to_wire().0, StatusCode::UpstreamUnavailable);

    // A read whose answer is lost changed nothing and keeps its error.
    let (addr, _requests, upstream) = spawn_upstream_answering(Vec::new());
    let err = relay_to(UpstreamEndpoint::Tcp(addr.to_string()))
        .forward(job, 7, &build_dict_get_frame(2, 7, b"k"))
        .expect_err("read");
    assert!(
        matches!(err, WorkerDataError::UpstreamUnavailable(_)),
        "{err:?}"
    );
    upstream.join().unwrap();
}

/// Keep the backup available until forward returns or its caller unwinds.
fn spawn_backup_upstream(
    answer: Vec<u8>,
) -> (
    SocketAddr,
    std::sync::mpsc::Sender<()>,
    thread::JoinHandle<bool>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind backup");
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let (done, finished) = std::sync::mpsc::channel();
    let backup = thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(1)))
                        .unwrap();
                    let came = read_one_rvdt_request(&mut stream).is_ok();
                    let _ = stream.write_all(&answer);
                    return came;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    match finished.recv_timeout(Duration::from_millis(5)) {
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        _ => return false,
                    }
                }
                Err(err) => panic!("backup accept: {err}"),
            }
        }
    });
    (addr, done, backup)
}

fn relay_to_pair(first: SocketAddr, second: SocketAddr) -> SocketDataUpstreamRelay {
    SocketDataUpstreamRelay::new_cluster(vec![
        UpstreamEndpoint::Tcp(first.to_string()),
        UpstreamEndpoint::Tcp(second.to_string()),
    ])
    .unwrap()
}

#[test]
fn an_unrelated_not_leader_does_not_resend_a_mutation() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());

    for (what, stream_id, reply_opcode) in [
        ("another stream", 99, opcode),
        ("another opcode", 1, Opcode::Ping as u16),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let refusal =
            encode_mock_not_leader_reply(stream_id, reply_opcode, &backup_addr.to_string());
        let (addr, requests, upstream) = spawn_upstream_answering(refusal);

        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }

    // A read answered for another stream is not handed to the caller as its answer.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok);
    let get = build_dict_get_frame(2, 7, b"k");
    let get_opcode = u16::from_le_bytes([get[8], get[9]]);
    let refusal = encode_mock_not_leader_reply(99, get_opcode, &backup_addr.to_string());
    let (addr, _requests, upstream) = spawn_upstream_answering(refusal);
    let result = relay_to_pair(addr, backup_addr).forward(job, 7, &get);
    let _ = done.send(());
    upstream.join().unwrap();
    backup.join().unwrap();
    assert!(
        matches!(result, Err(WorkerDataError::Protocol(_))),
        "{result:?}"
    );
}

fn encode_mock_refusal(stream_id: u64, opcode: u16, status: u16, payload: &[u8]) -> Vec<u8> {
    let mut frame = encode_mock_ok_reply(stream_id, opcode, payload);
    frame[10..12].copy_from_slice(&status.to_le_bytes());
    frame
}

#[test]
fn a_malformed_refusal_does_not_resend_a_mutation() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());
    let str_bytes = |s: &[u8]| [&(s.len() as u32).to_le_bytes()[..], s].concat();
    let ping = Opcode::Ping as u16;

    for (what, stream_id, reply_opcode, status, payload) in [
        (
            "NotLeader, no body",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            vec![],
        ),
        (
            "NotLeader, no message",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            str_bytes(b""),
        ),
        (
            "NotLeader, trailing byte",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            [str_bytes(b""), str_bytes(b"not leader"), vec![0]].concat(),
        ),
        (
            "NotLeader, hint not UTF-8",
            1,
            opcode,
            RVDT_STATUS_NOT_LEADER,
            [str_bytes(&[0xff]), str_bytes(b"not leader")].concat(),
        ),
        ("Draining, no body", 1, opcode, RVDT_STATUS_DRAINING, vec![]),
        (
            "Draining, short message",
            1,
            opcode,
            RVDT_STATUS_DRAINING,
            vec![9, 0, 0, 0, b'x'],
        ),
        (
            "drain notice, no body",
            0,
            ping,
            RVDT_STATUS_DRAINING,
            vec![],
        ),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let refusal = encode_mock_refusal(stream_id, reply_opcode, status, &payload);
        let (addr, requests, upstream) = spawn_upstream_answering(refusal);

        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }

    // A read is not answered with a refusal the relay could not decode.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok);
    let get = build_dict_get_frame(2, 7, b"k");
    let get_opcode = u16::from_le_bytes([get[8], get[9]]);
    let refusal = encode_mock_refusal(2, get_opcode, RVDT_STATUS_NOT_LEADER, &[]);
    let (addr, _requests, upstream) = spawn_upstream_answering(refusal);
    let result = relay_to_pair(addr, backup_addr).forward(job, 7, &get);
    let _ = done.send(());
    upstream.join().unwrap();
    backup.join().unwrap();
    assert!(
        matches!(result, Err(WorkerDataError::Protocol(_))),
        "{result:?}"
    );
}

#[test]
fn a_drain_notice_resends_a_mutation_and_a_draining_frame_for_another_stream_does_not() {
    let job = JobId::new(0, 1);
    let add = build_counter_add_frame(1, 7, 1);
    let opcode = u16::from_le_bytes([add[8], add[9]]);
    let ok = encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes());

    // The notice says every request the connection executed was answered: this one did not run.
    let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
    let (addr, requests, upstream) =
        spawn_upstream_answering(encode_mock_draining_reply(0, Opcode::Ping as u16));
    let reply = relay_to_pair(addr, backup_addr)
        .forward(job, 7, &add)
        .expect("resent after the drain notice");
    let _ = done.send(());
    upstream.join().unwrap();
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(
        backup.join().unwrap(),
        "the mutation went to the second endpoint"
    );
    assert_eq!(reply, ok);

    for (what, stream_id, reply_opcode) in [
        ("another stream", 99, opcode),
        ("Ping on another stream", 99, Opcode::Ping as u16),
        ("stream 0 and not Ping", 0, opcode),
    ] {
        let (backup_addr, done, backup) = spawn_backup_upstream(ok.clone());
        let (addr, requests, upstream) =
            spawn_upstream_answering(encode_mock_draining_reply(stream_id, reply_opcode));
        let result = relay_to_pair(addr, backup_addr).forward(job, 7, &add);
        let _ = done.send(());
        upstream.join().unwrap();
        assert_eq!(requests.load(Ordering::SeqCst), 1, "{what}");
        assert!(
            !backup.join().unwrap(),
            "{what}: the second endpoint received a copy of the mutation; result={result:?}"
        );
        assert!(
            matches!(result, Err(WorkerDataError::UpstreamOutcomeUnknown(_))),
            "{what}: {result:?}"
        );
    }
}

/// What the scripted upstream of the next test does to its first connection once it has answered
/// one request on it.
#[derive(Clone, Copy, Debug)]
enum IdleFate {
    Closed,
    DrainNotice,
}

#[test]
fn a_pooled_connection_the_upstream_gave_up_is_not_used_for_the_next_request() {
    let job = JobId::new(0, 1);
    let add = |stream_id| build_counter_add_frame(stream_id, 7, 1);
    let opcode = Opcode::CounterAdd as u16;

    for fate in [IdleFate::Closed, IdleFate::DrainNotice] {
        let dir = TempTestDir::new("pooled-liveness");
        let socket = dir.path().join("upstream.sock");
        let listener = UnixListener::bind(&socket).expect("bind upstream");
        let (settled_tx, settled_rx) = std::sync::mpsc::channel();

        // A Unix socket: the peer sees a close or a write before the call that made it returns.
        let upstream = thread::spawn(move || {
            let answer_one = |stream: &mut std::os::unix::net::UnixStream| {
                let mut hdr = [0u8; RVDT_HEADER_LEN];
                stream.read_exact(&mut hdr).expect("request header");
                let stream_id = u64::from_le_bytes(hdr[12..20].try_into().unwrap());
                let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
                stream
                    .read_exact(&mut vec![0u8; len])
                    .expect("request body");
                stream
                    .write_all(&encode_mock_ok_reply(
                        stream_id,
                        opcode,
                        &1i64.to_le_bytes(),
                    ))
                    .expect("answer");
                stream_id
            };
            listener.set_nonblocking(true).unwrap();
            let accept = || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "no connection from the relay");
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("accept: {err}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
            };
            let mut first = accept();
            assert_eq!(answer_one(&mut first), 1);
            let kept = match fate {
                IdleFate::Closed => {
                    drop(first);
                    None
                }
                IdleFate::DrainNotice => {
                    first
                        .write_all(&encode_mock_draining_reply(0, Opcode::Ping as u16))
                        .expect("drain notice");
                    Some(first)
                }
            };
            settled_tx.send(()).unwrap();

            let mut second = accept();
            assert_eq!(answer_one(&mut second), 2);
            if let Some(mut kept) = kept {
                kept.set_nonblocking(true).unwrap();
                let read = kept.read(&mut [0u8; 1]);
                assert!(
                    !matches!(read, Ok(n) if n > 0),
                    "the notified connection carried another request"
                );
            }
        });

        let relay = SocketDataUpstreamRelay::new_cluster(vec![UpstreamEndpoint::Unix(socket)])
            .unwrap()
            .with_io_timeout(Duration::from_secs(10));
        let first = relay.forward(job, 7, &add(1));
        let settled = settled_rx.recv_timeout(Duration::from_secs(10));
        let reply = relay.forward(job, 7, &add(2));
        upstream
            .join()
            .unwrap_or_else(|_| panic!("{fate:?}: peer failed; first={first:?} reply={reply:?}"));
        settled.expect("peer settled the first connection");
        assert_eq!(
            first.as_ref().ok(),
            Some(&encode_mock_ok_reply(1, opcode, &1i64.to_le_bytes())),
            "{fate:?}: first={first:?}"
        );
        assert_eq!(
            reply.as_ref().ok(),
            Some(&encode_mock_ok_reply(2, opcode, &1i64.to_le_bytes())),
            "{fate:?}: {reply:?}"
        );
    }
}

/// A drain notice sent in the TLS record of the last answer is decrypted with it, so the socket
/// of the pooled connection shows nothing: only rustls knows the connection was given up.
#[test]
fn a_tls_connection_whose_drain_notice_came_with_the_last_answer_is_not_reused() {
    type Tls = rustls::StreamOwned<rustls::ServerConnection, std::net::TcpStream>;
    fn read_request(tls: &mut Tls) -> std::io::Result<u64> {
        let mut hdr = [0u8; RVDT_HEADER_LEN];
        tls.read_exact(&mut hdr)?;
        let len = u32::from_le_bytes(hdr[20..24].try_into().unwrap()) as usize;
        tls.read_exact(&mut vec![0u8; len])?;
        Ok(u64::from_le_bytes(hdr[12..20].try_into().unwrap()))
    }

    let job = JobId::new(0, 1);
    let opcode = Opcode::CounterAdd as u16;
    let ok = move |stream_id| encode_mock_ok_reply(stream_id, opcode, &1i64.to_le_bytes());
    let dir = TempTestDir::new("tls-buffered-drain");
    let auth = new_authority(TRUST_DOMAIN);
    let leaf = issue_leaf(&auth, TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-a"));
    let paths = pem_paths(dir.path(), "relay", TRUST_DOMAIN);
    write_svid_pem_files(&paths, &leaf, &auth.trust_bundle_store().current()).expect("write leaf");

    for notified in [true, false] {
        let (cfg, handshakes) = recording_mtls_server_config(&auth);
        let cfg = Arc::new(cfg);
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind peer");
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let (settled_tx, settled_rx) = std::sync::mpsc::channel();

        let peer = thread::spawn(move || {
            let accept = || -> Tls {
                let deadline = Instant::now() + Duration::from_secs(5);
                let tcp = loop {
                    match listener.accept() {
                        Ok((tcp, _)) => break tcp,
                        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                            assert!(Instant::now() < deadline, "no connection from the relay");
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(err) => panic!("peer accept: {err}"),
                    }
                };
                tcp.set_nonblocking(false).unwrap();
                tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                rustls::StreamOwned::new(
                    rustls::ServerConnection::new(Arc::clone(&cfg)).unwrap(),
                    tcp,
                )
            };
            let mut first = accept();
            assert_eq!(read_request(&mut first).expect("first request"), 1);
            let mut flight = ok(1);
            if notified {
                flight.extend(encode_mock_draining_reply(0, Opcode::Ping as u16));
            }
            first.write_all(&flight).expect("answer");
            first.flush().expect("flush");
            settled_tx.send(()).unwrap();

            if notified {
                let mut second = accept();
                assert_eq!(read_request(&mut second).expect("second request"), 2);
                second.write_all(&ok(2)).expect("second answer");
                second.flush().expect("flush");
                let brief = Some(Duration::from_millis(100));
                first.sock.set_read_timeout(brief).unwrap();
                assert!(
                    read_request(&mut first).is_err(),
                    "the notified connection carried another request"
                );
            } else {
                assert_eq!(read_request(&mut first).expect("reused connection"), 2);
                first.write_all(&ok(2)).expect("second answer");
                first.flush().expect("flush");
            }
        });

        let (relay, _reloader) = build_reloading_relay(addr, &paths);
        let first = relay.forward(job, 7, &build_counter_add_frame(1, 7, 1));
        let settled = settled_rx.recv_timeout(Duration::from_secs(10));
        let second = relay.forward(job, 7, &build_counter_add_frame(2, 7, 1));
        peer.join()
            .unwrap_or_else(|_| panic!("notified={notified}: peer failed; second={second:?}"));
        settled.expect("peer answered the first request");
        assert_eq!(first.ok(), Some(ok(1)), "notified={notified}");
        assert_eq!(second.ok(), Some(ok(2)), "notified={notified}");
        assert_eq!(
            handshakes.lock().unwrap().len(),
            if notified { 2 } else { 1 },
            "notified={notified}"
        );
    }
}
