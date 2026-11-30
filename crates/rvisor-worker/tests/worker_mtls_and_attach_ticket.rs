#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_svid::{
    AttachTicketClaims, AttachTicketIssuer, AttachTicketKeyPair, AttachTicketKind,
    AttachTicketVerifier, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    LeafRotationSchedule, MtlsTcpAcceptor, MtlsTcpConnector, ParsedCert, PeerPolicy,
    RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TicketError, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};
use rvisor_protocol::{JobId, PlacementEpoch};
use rvisor_worker::attach_ticket::{
    ATTACH_TICKET_HEADER, AttachRequestContext, AttachTicketRejectReason, WorkerAttachTicketGuard,
    extract_attach_ticket_from_http,
};
use rvisor_worker::mtls::{
    WorkerMtlsConfig, WorkerMtlsConnector, WorkerMtlsError, WorkerMtlsListener,
};

fn loopback_ephemeral() -> SocketAddr {
    "127.0.0.1:0".parse().unwrap()
}

fn bootstrap_authority(trust_domain: &str, now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap two-loop authority")
}

fn write_framed(stream: &mut impl Write, payload: &[u8]) {
    let len = u32::try_from(payload.len()).unwrap();
    stream.write_all(&len.to_le_bytes()).unwrap();
    stream.write_all(payload).unwrap();
    stream.flush().unwrap();
}

fn read_framed(stream: &mut impl Read) -> Vec<u8> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).unwrap();
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).unwrap();
    buf
}

fn leaf_serial(cert_der: &[u8]) -> Vec<u8> {
    ParsedCert::from_der(cert_der)
        .expect("parse presented leaf cert")
        .serial
}

// ============================================================================
// 1. WorkerMtlsListener & WorkerMtlsConnector: Authorized Roles & Echo
// ============================================================================

#[test]
fn worker_mtls_listener_accepts_authorized_control_peers_and_echoes_payload() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-01")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());

    let listener = WorkerMtlsListener::bind(
        loopback_ephemeral(),
        WorkerMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            worker_resolver,
            bundle.clone(),
        ),
    )
    .expect("bind WorkerMtlsListener");
    let addr = listener.local_addr().unwrap();

    let roles = [
        SvidRole::scheduler("us-west", "sched-1"),
        SvidRole::api("us-west", "api-1"),
        SvidRole::edge("us-west", "edge-1"),
        SvidRole::worker("us-west", "w-02"),
    ];

    let expected_count = roles.len();
    let server = thread::spawn(move || {
        let mut accepted = Vec::with_capacity(expected_count);
        for _ in 0..expected_count {
            let (mut stream, peer_svid) = listener
                .accept_control_peer()
                .expect("accept authorized control peer");
            let msg = read_framed(&mut stream);
            write_framed(&mut stream, &msg);
            accepted.push(peer_svid);
        }
        accepted
    });

    let mut expected_ids = Vec::with_capacity(roles.len());
    for role in &roles {
        let peer_id = SvidId::from_role("rvisor.internal", role).unwrap();
        let peer_leaf = auth.issue_leaf(&peer_id, now - 60, 3600).unwrap();
        let peer_resolver = Arc::new(RotatingSvidStore::new(&peer_leaf).unwrap());

        let connector =
            WorkerMtlsConnector::new("rvisor.internal", "us-west", peer_resolver, bundle.clone())
                .expect("build connector");
        let (mut client_stream, server_svid) = connector
            .connect_worker(addr, "rvisor.internal")
            .expect("connect to worker listener");
        assert_eq!(server_svid, worker_id);

        let payload = format!("ping:{}", peer_id.to_spiffe_uri());
        write_framed(&mut client_stream, payload.as_bytes());
        assert_eq!(read_framed(&mut client_stream), payload.as_bytes());
        expected_ids.push(peer_id);
    }

    let accepted_ids = server.join().expect("server thread panicked");
    assert_eq!(accepted_ids, expected_ids);
}

#[test]
fn worker_mtls_listener_rejects_log_peer_and_wrong_trust_domain() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-01")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());

    let listener = WorkerMtlsListener::bind(
        loopback_ephemeral(),
        WorkerMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            worker_resolver,
            bundle.clone(),
        ),
    )
    .expect("bind WorkerMtlsListener");
    let addr = listener.local_addr().unwrap();

    // Case A: Unauthorized role (Log) in same trust domain.
    let log_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::log("us-west", "shard-0", "log-0"),
    )
    .unwrap();
    let log_leaf = auth.issue_leaf(&log_id, now - 60, 3600).unwrap();
    let log_resolver = Arc::new(RotatingSvidStore::new(&log_leaf).unwrap());
    let log_connector =
        WorkerMtlsConnector::new("rvisor.internal", "us-west", log_resolver, bundle.clone())
            .unwrap();

    // Case B: Different trust domain (even with Scheduler role).
    let foreign_auth = bootstrap_authority("evil.internal", now);
    let foreign_sched_id = SvidId::from_role(
        "evil.internal",
        &SvidRole::scheduler("us-west", "sched-evil"),
    )
    .unwrap();
    let foreign_leaf = foreign_auth
        .issue_leaf(&foreign_sched_id, now - 60, 3600)
        .unwrap();
    let foreign_resolver = Arc::new(RotatingSvidStore::new(&foreign_leaf).unwrap());
    let foreign_client_cfg = build_mtls_client_config(
        foreign_resolver,
        bundle,
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let foreign_connector = MtlsTcpConnector::new(foreign_client_cfg);

    let server = thread::spawn(move || {
        let r1 = listener.accept_control_peer();
        let r2 = listener.accept_control_peer();
        (r1, r2)
    });

    // Attempt 1: Log peer rejected.
    let c1 = log_connector.connect_worker(addr, "rvisor.internal");
    if let Ok((mut s, _)) = c1 {
        let mut buf = [0u8; 1];
        assert!(s.read(&mut buf).is_err() || s.read(&mut buf).unwrap_or(0) == 0);
    }

    // Attempt 2: Wrong trust domain rejected.
    let c2 = foreign_connector.connect(addr, "rvisor.internal");
    if let Ok(mut s) = c2 {
        let mut buf = [0u8; 1];
        assert!(s.read(&mut buf).is_err() || s.read(&mut buf).unwrap_or(0) == 0);
    }

    let (r1, r2) = server.join().expect("server thread panicked");
    assert!(r1.is_err(), "Log peer must be rejected by worker listener");
    assert!(
        r2.is_err(),
        "Foreign trust domain peer must be rejected by worker listener"
    );
}

#[test]
fn worker_mtls_listener_role_scoped_accept_helpers() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-01")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());

    let listener = WorkerMtlsListener::bind(
        loopback_ephemeral(),
        WorkerMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            worker_resolver,
            bundle.clone(),
        ),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let sched_id =
        SvidId::from_role("rvisor.internal", &SvidRole::scheduler("us-west", "s-1")).unwrap();
    let api_id = SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "a-1")).unwrap();

    let sched_leaf = auth.issue_leaf(&sched_id, now - 60, 3600).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();

    let sched_conn = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();
    let api_conn = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        bundle,
    )
    .unwrap();

    let server = thread::spawn(move || {
        // 1. accept_scheduler succeeds for Scheduler
        let (_, p1) = listener.accept_scheduler().expect("accept scheduler");
        // 2. accept_scheduler rejects Api with UnauthorizedPeer
        let r2 = listener.accept_scheduler();
        // 3. accept_api_or_edge succeeds for Api
        let (_, p3) = listener.accept_api_or_edge().expect("accept api");
        // 4. accept_api_or_edge rejects Scheduler with UnauthorizedPeer
        let r4 = listener.accept_api_or_edge();
        (p1, r2, p3, r4)
    });

    let _ = sched_conn.connect_worker(addr, "rvisor.internal").unwrap();
    let _ = api_conn.connect_worker(addr, "rvisor.internal");
    let _ = api_conn.connect_worker(addr, "rvisor.internal").unwrap();
    let _ = sched_conn.connect_worker(addr, "rvisor.internal");

    let (p1, r2, p3, r4) = server.join().expect("server thread panicked");
    assert_eq!(p1, sched_id);
    assert!(matches!(
        r2,
        Err(WorkerMtlsError::UnauthorizedPeer {
            expected: "scheduler",
            ..
        })
    ));
    assert_eq!(p3, api_id);
    assert!(matches!(
        r4,
        Err(WorkerMtlsError::UnauthorizedPeer {
            expected: "api or edge",
            ..
        })
    ));
}

#[test]
fn worker_mtls_connector_dials_scheduler_membership_log_and_rejects_role_mismatch() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-10")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());

    let connector = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        worker_resolver,
        bundle.clone(),
    )
    .unwrap();

    // Helper to spawn a single-accept mTLS server with a given SvidRole.
    let spawn_role_server = |role: SvidRole| {
        let server_id = SvidId::from_role("rvisor.internal", &role).unwrap();
        let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
        let resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());
        let policy =
            PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]);
        let server_cfg = build_mtls_server_config(resolver, bundle.clone(), policy).unwrap();
        let acceptor = MtlsTcpAcceptor::new(server_cfg);
        let tcp = TcpListener::bind(loopback_ephemeral()).unwrap();
        let addr = tcp.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let (sock, _) = tcp.accept().unwrap();
            acceptor.accept(sock).map(|mut s| {
                let msg = read_framed(&mut s);
                write_framed(&mut s, &msg);
            })
        });
        (addr, server_id, handle)
    };

    // Scheduler
    let (sched_addr, sched_id, h_sched) = spawn_role_server(SvidRole::scheduler("us-west", "s-1"));
    let (mut s, peer) = connector
        .connect_scheduler(sched_addr, "rvisor.internal")
        .unwrap();
    assert_eq!(peer, sched_id);
    write_framed(&mut s, b"sched-ping");
    assert_eq!(read_framed(&mut s), b"sched-ping");
    h_sched.join().unwrap().unwrap();

    // Membership
    let (mem_addr, mem_id, h_mem) = spawn_role_server(SvidRole::membership("us-west", "m-1"));
    let (mut s, peer) = connector
        .connect_membership(mem_addr, "rvisor.internal")
        .unwrap();
    assert_eq!(peer, mem_id);
    write_framed(&mut s, b"mem-ping");
    assert_eq!(read_framed(&mut s), b"mem-ping");
    h_mem.join().unwrap().unwrap();

    // Log
    let (log_addr, log_id, h_log) = spawn_role_server(SvidRole::log("us-west", "sh-0", "l-1"));
    let (mut s, peer) = connector.connect_log(log_addr, "rvisor.internal").unwrap();
    assert_eq!(peer, log_id);
    write_framed(&mut s, b"log-ping");
    assert_eq!(read_framed(&mut s), b"log-ping");
    h_log.join().unwrap().unwrap();

    // Role mismatch: dialing a Log server with connect_scheduler must fail.
    let (wrong_addr, _, h_wrong) = spawn_role_server(SvidRole::log("us-west", "sh-0", "l-2"));
    let err = connector.connect_scheduler(wrong_addr, "rvisor.internal");
    assert!(
        err.is_err(),
        "connect_scheduler must reject a server presenting a Log SVID"
    );
    let _ = h_wrong.join();
}

// ============================================================================
// 2. Zero-Downtime Hot Leaf SVID Rotation on Both Listener and Connector
// ============================================================================

#[test]
fn worker_mtls_zero_downtime_hot_leaf_rotation_on_listener_and_connector() {
    let now = now_unix_secs();
    let auth = Arc::new(bootstrap_authority("rvisor.internal", now));
    let bundle = auth.trust_bundle_store();

    let server_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-srv")).unwrap();
    let client_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-cli")).unwrap();

    let server_leaf_1 = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let client_leaf_1 = auth.issue_leaf(&client_id, now - 60, 3600).unwrap();

    let server_serial_1 = leaf_serial(server_leaf_1.cert_chain_der[0].as_ref());
    let client_serial_1 = leaf_serial(client_leaf_1.cert_chain_der[0].as_ref());

    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf_1).unwrap());
    let client_resolver = Arc::new(RotatingSvidStore::new(&client_leaf_1).unwrap());

    let listener = WorkerMtlsListener::bind(
        loopback_ephemeral(),
        WorkerMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            Arc::clone(&server_resolver),
            bundle.clone(),
        )
        .with_rotation_schedule(LeafRotationSchedule::new(0.5)),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    let connector = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::clone(&client_resolver),
        bundle,
    )
    .unwrap();

    // Spawn a background SvidRotationWorker on the listener with a controllable clock.
    let fake_clock = Arc::new(AtomicI64::new(now));
    let clock_clone = Arc::clone(&fake_clock);
    let auth_clone = Arc::clone(&auth);
    let server_id_clone = server_id.clone();
    let issued_count = Arc::new(AtomicUsize::new(0));
    let issued_clone = Arc::clone(&issued_count);

    let _rotation_guard = listener
        .spawn_rotation_worker_with_clock(
            Duration::from_millis(10),
            server_leaf_1,
            move || clock_clone.load(Ordering::Acquire),
            move |_now_ts| {
                issued_clone.fetch_add(1, Ordering::AcqRel);
                auth_clone.issue_leaf(&server_id_clone, now - 30, 3600)
            },
        )
        .expect("spawn rotation worker");

    let server = thread::spawn(move || {
        // Connection 1 (before rotation) stays open across rotation.
        let (mut s1, _) = listener.accept_control_peer().unwrap();
        let req1 = read_framed(&mut s1);
        write_framed(&mut s1, &req1);

        // Connection 2 (after both server and client rotated).
        let (mut s2, _) = listener.accept_control_peer().unwrap();
        let req2 = read_framed(&mut s2);
        write_framed(&mut s2, &req2);

        // Connection 1 still exchanges bytes seamlessly after rotation.
        let req1_after = read_framed(&mut s1);
        write_framed(&mut s1, &req1_after);

        let (c1, _) = s1.into_inner();
        let (c2, _) = s2.into_inner();
        let cli_serial_1 = leaf_serial(c1.peer_certificates().unwrap()[0].as_ref());
        let cli_serial_2 = leaf_serial(c2.peer_certificates().unwrap()[0].as_ref());
        (cli_serial_1, cli_serial_2, listener.leaf_rotations())
    });

    // Connection 1 before rotation.
    let (mut c1, _) = connector.connect_worker(addr, "rvisor.internal").unwrap();
    write_framed(&mut c1, b"conn1-before");
    assert_eq!(read_framed(&mut c1), b"conn1-before");

    // Trigger listener background rotation by advancing fake clock past 50% TTL.
    fake_clock.store(now + 2000, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while issued_count.load(Ordering::Acquire) == 0 {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for SvidRotationWorker to rotate listener leaf"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Also hot-rotate the connector's leaf SVID directly via rotate_leaf.
    let client_leaf_2 = auth.issue_leaf(&client_id, now - 30, 3600).unwrap();
    let client_serial_2_expected = leaf_serial(client_leaf_2.cert_chain_der[0].as_ref());
    assert_ne!(client_serial_1, client_serial_2_expected);
    connector
        .rotate_leaf(&client_leaf_2)
        .expect("rotate connector leaf");
    assert_eq!(connector.leaf_rotations(), 1);

    // Connection 2 after rotation: must present new serials on both sides.
    let (mut c2, _) = connector.connect_worker(addr, "rvisor.internal").unwrap();
    write_framed(&mut c2, b"conn2-after");
    assert_eq!(read_framed(&mut c2), b"conn2-after");

    // Existing connection 1 continues unaffected.
    write_framed(&mut c1, b"conn1-after");
    assert_eq!(read_framed(&mut c1), b"conn1-after");

    let (conn1, _) = c1.into_inner();
    let (conn2, _) = c2.into_inner();
    let observed_srv_serial_1 = leaf_serial(conn1.peer_certificates().unwrap()[0].as_ref());
    let observed_srv_serial_2 = leaf_serial(conn2.peer_certificates().unwrap()[0].as_ref());
    assert_eq!(observed_srv_serial_1, server_serial_1);
    assert_ne!(
        observed_srv_serial_1, observed_srv_serial_2,
        "new connection must observe rotated server leaf serial"
    );

    let (observed_cli_serial_1, observed_cli_serial_2, srv_rotations) =
        server.join().expect("server thread panicked");
    assert_eq!(observed_cli_serial_1, client_serial_1);
    assert_eq!(observed_cli_serial_2, client_serial_2_expected);
    assert!(srv_rotations >= 1);
}

// ============================================================================
// 3. Attach Ticket Extraction, Verification, Replay Guard & Key Rotation
// ============================================================================

#[test]
fn attach_ticket_http_extraction_precedence_and_fallback() {
    // Header takes precedence over query param (case-insensitive header name).
    let headers = vec![
        ("Host".to_owned(), "worker.internal".to_owned()),
        (
            "x-rvisor-attach-ticket".to_owned(),
            "  hdr-tok  ".to_owned(),
        ),
    ];
    assert_eq!(
        extract_attach_ticket_from_http(&headers, Some("foo=1&ticket=qry-tok")),
        Some("hdr-tok")
    );

    // Query fallback when header is absent (both with and without leading '?').
    let no_headers: Vec<(String, String)> = Vec::new();
    assert_eq!(
        extract_attach_ticket_from_http(&no_headers, Some("?foo=1&ticket=qry-tok&bar=2")),
        Some("qry-tok")
    );
    assert_eq!(
        extract_attach_ticket_from_http(&no_headers, Some("ticket=qry-only")),
        Some("qry-only")
    );

    // Blank header and blank query return None.
    let blank_headers = vec![(ATTACH_TICKET_HEADER.to_owned(), "   ".to_owned())];
    assert_eq!(
        extract_attach_ticket_from_http(&blank_headers, Some("ticket=   &x=1")),
        None
    );
    assert_eq!(extract_attach_ticket_from_http(&no_headers, None), None);
}

#[test]
fn attach_ticket_guard_end_to_end_claims_replay_rotation_and_bounded_eviction() {
    let key1 = AttachTicketKeyPair::generate(1).unwrap();
    let issuer = AttachTicketIssuer::new(key1.clone());
    let verifier = Arc::new(AttachTicketVerifier::new([key1.public_key()]));

    let guard = WorkerAttachTicketGuard::new(Arc::clone(&verifier))
        .with_expected_target_addr("10.0.0.5:9443")
        .with_replay_capacity(3);

    let job_id = JobId::new(0, 42);
    let other_job_id = JobId::new(0, 999);
    let now_ms: u64 = 1_700_000_000_000;

    let ctx_pty = AttachRequestContext {
        job_id,
        tenant_id: 7,
        epoch: 3,
        required_kind: Some(AttachTicketKind::Pty),
    };
    let ctx_exec = AttachRequestContext {
        job_id,
        tenant_id: 7,
        epoch: 3,
        required_kind: Some(AttachTicketKind::Exec),
    };

    // 1. Valid Pty ticket extracted from HTTP header succeeds.
    let pty_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Pty,
        101,
        "10.0.0.5:9443",
        now_ms,
    );
    let pty_token = issuer.issue(&pty_claims).unwrap();
    let headers = vec![(ATTACH_TICKET_HEADER.to_owned(), pty_token.clone())];
    let extracted = extract_attach_ticket_from_http(&headers, None).unwrap();

    // 2. Claim mismatches BEFORE consumption must fail without burning session_id 101.
    let wrong_job = AttachRequestContext {
        job_id: other_job_id,
        ..ctx_pty.clone()
    };
    assert_eq!(
        guard.verify_and_consume(extracted, &wrong_job, now_ms + 100),
        Err(AttachTicketRejectReason::JobMismatch {
            expected: other_job_id,
            actual: job_id,
        })
    );

    let wrong_tenant = AttachRequestContext {
        tenant_id: 888,
        ..ctx_pty.clone()
    };
    assert_eq!(
        guard.verify_and_consume(extracted, &wrong_tenant, now_ms + 100),
        Err(AttachTicketRejectReason::TenantMismatch {
            expected: 888,
            actual: 7,
        })
    );

    let wrong_epoch = AttachRequestContext {
        epoch: 4,
        ..ctx_pty.clone()
    };
    assert_eq!(
        guard.verify_and_consume(extracted, &wrong_epoch, now_ms + 100),
        Err(AttachTicketRejectReason::EpochMismatch {
            expected: 4,
            actual: 3,
        })
    );

    assert_eq!(
        guard.verify_and_consume(extracted, &ctx_exec, now_ms + 100),
        Err(AttachTicketRejectReason::KindMismatch {
            expected: AttachTicketKind::Exec,
            actual: AttachTicketKind::Pty,
        })
    );
    assert_eq!(guard.active_replay_entries(), 0);

    // Now consume with matching context: succeeds!
    let verified = guard
        .verify_and_consume(extracted, &ctx_pty, now_ms + 100)
        .expect("valid Pty ticket must succeed");
    assert_eq!(verified, pty_claims);
    assert_eq!(guard.active_replay_entries(), 1);

    // 3. Exact replay of session_id 101 is rejected.
    assert_eq!(
        guard.verify_and_consume(extracted, &ctx_pty, now_ms + 200),
        Err(AttachTicketRejectReason::SessionReplayed { session_id: 101 })
    );

    // 4. Target address mismatch rejected.
    let bad_addr_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Exec,
        102,
        "10.0.0.99:9443",
        now_ms,
    );
    let bad_addr_tok = issuer.issue(&bad_addr_claims).unwrap();
    assert_eq!(
        guard.verify_and_consume(&bad_addr_tok, &ctx_exec, now_ms + 100),
        Err(AttachTicketRejectReason::TargetAddrMismatch {
            expected: "10.0.0.5:9443".to_owned(),
            actual: "10.0.0.99:9443".to_owned(),
        })
    );

    // 5. Valid Exec ticket via query fallback succeeds.
    let exec_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Exec,
        103,
        "10.0.0.5:9443",
        now_ms,
    );
    let exec_tok = issuer.issue(&exec_claims).unwrap();
    let q = format!("ticket={exec_tok}");
    let extracted_q = extract_attach_ticket_from_http(&[], Some(&q)).unwrap();
    let verified_exec = guard
        .verify_and_consume(extracted_q, &ctx_exec, now_ms + 100)
        .expect("valid Exec ticket must succeed");
    assert_eq!(verified_exec, exec_claims);
    assert_eq!(guard.active_replay_entries(), 2);

    // 6. Expired ticket rejected.
    assert_eq!(
        guard.verify_and_consume(extracted, &ctx_pty, pty_claims.exp_unix_ms + 1),
        Err(AttachTicketRejectReason::Ticket(TicketError::Expired))
    );

    // 7. Tampered signature rejected.
    // Mutate the second-to-last base64url character so all 6 bits belong to the
    // signature payload; the final character carries unused trailing bits that
    // strict base64url decoding rejects as Malformed before signature check (#1238).
    let mut tampered = exec_tok.clone().into_bytes();
    let idx = tampered.len() - 2;
    tampered[idx] = if tampered[idx] == b'A' { b'B' } else { b'A' };
    let tampered = String::from_utf8(tampered).unwrap();
    assert_eq!(
        guard.verify_and_consume(&tampered, &ctx_exec, now_ms + 100),
        Err(AttachTicketRejectReason::Ticket(
            TicketError::InvalidSignature
        ))
    );

    // 8. Key rotation: add key 2 to verifier, rotate issuer to key 2; both in-flight (kid 1)
    //    and newly issued (kid 2) tickets validate seamlessly.
    let inflight_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Pty,
        104,
        "10.0.0.5:9443",
        now_ms,
    );
    let inflight_tok = issuer.issue(&inflight_claims).unwrap();

    let key2 = AttachTicketKeyPair::generate(2).unwrap();
    verifier.add_key(key2.public_key());
    issuer.rotate_key(key2);

    let new_key_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Pty,
        105,
        "10.0.0.5:9443",
        now_ms,
    );
    let new_key_tok = issuer.issue(&new_key_claims).unwrap();

    assert_eq!(
        guard
            .verify_and_consume(&inflight_tok, &ctx_pty, now_ms + 200)
            .expect("in-flight kid=1 ticket valid during overlap"),
        inflight_claims
    );
    // Replay cache capacity is 3; inserting 105 evicts oldest (101) cleanly.
    assert_eq!(guard.active_replay_entries(), 3);
    assert_eq!(
        guard
            .verify_and_consume(&new_key_tok, &ctx_pty, now_ms + 200)
            .expect("new kid=2 ticket valid immediately after rotation"),
        new_key_claims
    );
    assert_eq!(
        guard.active_replay_entries(),
        3,
        "replay cache must stay bounded at configured capacity"
    );

    // 9. Advancing now_unix_ms past earlier expirations evicts expired replay entries.
    let later_ms = now_ms + 120_000;
    let later_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        7,
        PlacementEpoch(3),
        AttachTicketKind::Pty,
        200,
        "10.0.0.5:9443",
        later_ms,
    );
    let later_tok = issuer.issue(&later_claims).unwrap();
    guard
        .verify_and_consume(&later_tok, &ctx_pty, later_ms)
        .expect("fresh ticket after prior expirations must succeed");
    assert_eq!(
        guard.active_replay_entries(),
        1,
        "expired replay entries must be evicted when now_unix_ms advances"
    );
}
