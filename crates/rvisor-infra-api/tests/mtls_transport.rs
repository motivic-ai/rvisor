#![forbid(unsafe_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::mtls::{
    ApiMtlsConfig, ApiMtlsConnector, ApiMtlsError, ApiMtlsListener, VerifiedApiPeer,
    verify_api_peer,
};
use rvisor_infra_log::mtls::{
    LogMtlsConfig, LogMtlsError, LogMtlsListener, LogPeerRole, VerifiedLogPeer,
};
use rvisor_infra_membership::mtls::{
    MembershipMtlsConfig, MembershipMtlsError, MembershipMtlsListener, MembershipPeerRole,
    VerifiedMembershipPeer,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafRotationSchedule, MtlsServerStream,
    MtlsTcpAcceptor, MtlsTcpConnector, MtlsTransportError, PeerPolicy, RotatingSvidStore, SvidId,
    SvidRole, SvidRoleKind, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs,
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

fn make_role_acceptor(
    auth: &TwoLoopAuthority,
    trust_domain: &str,
    region: &str,
    server_role: &SvidRole,
    now: i64,
) -> (TcpListener, MtlsTcpAcceptor, SvidId) {
    let server_id = SvidId::from_role(trust_domain, server_role).unwrap();
    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());
    let server_cfg = build_mtls_server_config(
        resolver,
        auth.trust_bundle_store(),
        PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Api]),
    )
    .unwrap();
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let listener = TcpListener::bind(loopback_ephemeral()).unwrap();
    (listener, acceptor, server_id)
}

fn make_client_connector(
    auth: &TwoLoopAuthority,
    client_id: &SvidId,
    server_trust_domain: &str,
    server_bundle: rvisor_infra_svid::TrustBundleStore,
    now: i64,
) -> MtlsTcpConnector {
    let client_leaf = auth.issue_leaf(client_id, now - 60, 3600).unwrap();
    let resolver = Arc::new(RotatingSvidStore::new(&client_leaf).unwrap());
    let client_cfg = build_mtls_client_config(
        resolver,
        server_bundle,
        PeerPolicy::roles_in_trust_domain(server_trust_domain, [SvidRoleKind::Api]),
    )
    .unwrap();
    MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(Duration::from_secs(5))
        .with_handshake_timeout(Duration::from_secs(5))
}

fn is_stray_transport_err(err: &MtlsTransportError, allow_early_eof: bool) -> bool {
    if err.is_non_tls_protocol_error() {
        return true;
    }
    allow_early_eof
        && matches!(
            err,
            MtlsTransportError::Io(io_err)
                if matches!(
                    io_err.kind(),
                    ErrorKind::UnexpectedEof | ErrorKind::ConnectionReset | ErrorKind::BrokenPipe
                )
        )
}

fn accept_tcp_mtls_skipping_strays(
    listener: &TcpListener,
    acceptor: &MtlsTcpAcceptor,
    allow_early_eof: bool,
) -> Result<MtlsServerStream, MtlsTransportError> {
    loop {
        let (tcp, _) = listener.accept().expect("accept tcp");
        match acceptor.accept(tcp) {
            Err(err) if is_stray_transport_err(&err, allow_early_eof) => continue,
            other => return other,
        }
    }
}

fn accept_log_mtls_skipping_strays(
    listener: &LogMtlsListener,
) -> Result<(MtlsServerStream, VerifiedLogPeer, SocketAddr), LogMtlsError> {
    loop {
        match listener.accept() {
            Err(LogMtlsError::Transport(ref err)) if is_stray_transport_err(err, true) => continue,
            other => return other,
        }
    }
}

fn accept_membership_mtls_skipping_strays(
    listener: &MembershipMtlsListener,
) -> Result<(MtlsServerStream, VerifiedMembershipPeer), MembershipMtlsError> {
    loop {
        match listener.accept() {
            Err(MembershipMtlsError::Transport(ref err)) if is_stray_transport_err(err, true) => {
                continue;
            }
            other => return other,
        }
    }
}

fn accept_api_internal_skipping_strays(
    listener: &ApiMtlsListener,
    allow_early_eof: bool,
) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
    loop {
        match listener.accept_internal_peer() {
            Err(ApiMtlsError::Transport(ref err))
                if is_stray_transport_err(err, allow_early_eof) =>
            {
                continue;
            }
            other => return other,
        }
    }
}

fn accept_api_edge_skipping_strays(
    listener: &ApiMtlsListener,
    allow_early_eof: bool,
) -> Result<(MtlsServerStream, VerifiedApiPeer), ApiMtlsError> {
    loop {
        match listener.accept_edge() {
            Err(ApiMtlsError::Transport(ref err))
                if is_stray_transport_err(err, allow_early_eof) =>
            {
                continue;
            }
            other => return other,
        }
    }
}

fn send_stray_non_tls_probe(addr: SocketAddr, bytes: &[u8]) {
    let mut stream = TcpStream::connect(addr).expect("connect stray non-TLS probe");
    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
    let _ = stream.write_all(bytes);
    let _ = stream.flush();
    // Wait until the server rejects and closes the stray connection so ordering with
    // the next real test client is deterministic.
    let mut drain = [0u8; 64];
    while matches!(stream.read(&mut drain), Ok(n) if n > 0) {}
}

// ============================================================================
// 1. ApiMtlsConnector dialing Log, Membership, Worker, Scheduler, Edge peers
// ============================================================================

#[test]
fn api_connector_dials_all_five_authorized_peer_roles_and_echoes_payloads() {
    let now = now_unix_secs();
    let td = "rvisor.internal";
    let region = "us-west";
    let auth = bootstrap_authority(td, now);
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(td, &SvidRole::api(region, "api-01")).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).unwrap());

    let connector = ApiMtlsConnector::new(
        ApiMtlsConfig::new(td, api_resolver, bundle.clone()).with_region(region),
    )
    .expect("build ApiMtlsConnector");

    // 1a. Real rvisor-infra-log::mtls::LogMtlsListener
    let log_id = SvidId::from_role(td, &SvidRole::log(region, "shard-0", "log-1")).unwrap();
    let log_leaf = auth.issue_leaf(&log_id, now - 60, 3600).unwrap();
    let log_listener = LogMtlsListener::bind(
        loopback_ephemeral(),
        LogMtlsConfig::new(
            td,
            region,
            Arc::new(RotatingSvidStore::new(&log_leaf).unwrap()),
            bundle.clone(),
        )
        .with_allowed_roles(vec![LogPeerRole::Api]),
    )
    .expect("bind LogMtlsListener");
    let log_addr = log_listener.local_addr().unwrap();

    let log_thread = thread::spawn(move || {
        let (mut stream, peer, _) =
            accept_log_mtls_skipping_strays(&log_listener).expect("log accept api");
        assert_eq!(peer.role, LogPeerRole::Api);
        assert_eq!(peer.peer_id, "api-01");
        let msg = read_framed(&mut stream);
        assert_eq!(msg, b"ping:log");
        write_framed(&mut stream, b"pong:log");
    });

    let (mut log_stream, verified_log) = connector
        .connect_log(log_addr, td)
        .expect("connect_log succeeds");
    assert_eq!(
        verified_log,
        VerifiedApiPeer {
            spiffe_id: log_id,
            spiffe_uri: "spiffe://rvisor.internal/region/us-west/log/shard-0/log-1".to_owned(),
            role: SvidRoleKind::Log,
            peer_id: "shard-0/log-1".to_owned(),
            region: region.to_owned(),
            trust_domain: td.to_owned(),
        }
    );
    write_framed(&mut log_stream, b"ping:log");
    assert_eq!(read_framed(&mut log_stream), b"pong:log");
    log_thread.join().expect("log thread panicked");

    // 1b. Real rvisor-infra-membership::mtls::MembershipMtlsListener
    let mem_id = SvidId::from_role(td, &SvidRole::membership(region, "mem-01")).unwrap();
    let mem_leaf = auth.issue_leaf(&mem_id, now - 60, 3600).unwrap();
    let mem_listener = MembershipMtlsListener::bind(
        loopback_ephemeral(),
        MembershipMtlsConfig::new(
            td,
            region,
            Arc::new(RotatingSvidStore::new(&mem_leaf).unwrap()),
            bundle,
        )
        .with_allowed_roles([MembershipPeerRole::Api]),
    )
    .expect("bind MembershipMtlsListener");
    let mem_addr = mem_listener.local_addr().unwrap();

    let mem_thread = thread::spawn(move || {
        let (mut stream, peer) =
            accept_membership_mtls_skipping_strays(&mem_listener).expect("membership accept api");
        assert_eq!(peer.role, MembershipPeerRole::Api);
        assert_eq!(peer.peer_id, "api-01");
        let msg = read_framed(&mut stream);
        assert_eq!(msg, b"ping:membership");
        write_framed(&mut stream, b"pong:membership");
    });

    let (mut mem_stream, verified_mem) = connector
        .connect_membership(mem_addr, td)
        .expect("connect_membership succeeds");
    assert_eq!(verified_mem.role, SvidRoleKind::Membership);
    assert_eq!(verified_mem.peer_id, "mem-01");
    write_framed(&mut mem_stream, b"ping:membership");
    assert_eq!(read_framed(&mut mem_stream), b"pong:membership");
    mem_thread.join().expect("membership thread panicked");

    // 1c. Worker, Scheduler, Edge via MtlsTcpAcceptor
    for (role, kind, expected_id, payload) in [
        (
            SvidRole::worker(region, "worker-7"),
            SvidRoleKind::Worker,
            "worker-7",
            b"ping:worker".as_slice(),
        ),
        (
            SvidRole::scheduler(region, "sched-2"),
            SvidRoleKind::Scheduler,
            "sched-2",
            b"ping:scheduler".as_slice(),
        ),
        (
            SvidRole::edge(region, "edge-9"),
            SvidRoleKind::Edge,
            "edge-9",
            b"ping:edge".as_slice(),
        ),
    ] {
        let (tcp_listener, acceptor, expected_svid) =
            make_role_acceptor(&auth, td, region, &role, now);
        let addr = tcp_listener.local_addr().unwrap();
        let expected_payload = payload.to_vec();
        let srv = thread::spawn(move || {
            let mut stream = accept_tcp_mtls_skipping_strays(&tcp_listener, &acceptor, true)
                .expect("server accept api");
            assert_eq!(
                stream.peer_svid().to_spiffe_uri(),
                "spiffe://rvisor.internal/region/us-west/api/api-01"
            );
            let req = read_framed(&mut stream);
            assert_eq!(req, expected_payload);
            write_framed(&mut stream, &req);
        });

        let (mut client_stream, verified) = match kind {
            SvidRoleKind::Worker => connector.connect_worker(addr, td),
            SvidRoleKind::Scheduler => connector.connect_scheduler(addr, td),
            SvidRoleKind::Edge => connector.connect_edge(addr, td),
            _ => unreachable!(),
        }
        .expect("connect to authorized role succeeds");

        assert_eq!(verified.spiffe_id, expected_svid);
        assert_eq!(verified.role, kind);
        assert_eq!(verified.peer_id, expected_id);
        assert_eq!(verified.region, region);
        assert_eq!(verified.trust_domain, td);

        write_framed(&mut client_stream, payload);
        assert_eq!(read_framed(&mut client_stream), payload);
        srv.join().expect("server thread panicked");
    }
}

#[test]
fn api_connector_rejects_wrong_server_role_and_wrong_region() {
    let now = now_unix_secs();
    let td = "rvisor.internal";
    let auth = bootstrap_authority(td, now);
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(td, &SvidRole::api("us-west", "api-1")).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();
    let connector = ApiMtlsConnector::new(
        ApiMtlsConfig::new(
            td,
            Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
            bundle,
        )
        .with_region("us-west"),
    )
    .unwrap();

    // Case A: connect_log dialing a Worker SVID must fail.
    let (worker_tcp, worker_acc, _) = make_role_acceptor(
        &auth,
        td,
        "us-west",
        &SvidRole::worker("us-west", "worker-imposter"),
        now,
    );
    let worker_addr = worker_tcp.local_addr().unwrap();
    let srv_a =
        thread::spawn(move || accept_tcp_mtls_skipping_strays(&worker_tcp, &worker_acc, false));
    let err = connector
        .connect_log(worker_addr, td)
        .expect_err("connect_log must reject a Worker server SVID");
    assert!(matches!(err, ApiMtlsError::Transport(_)));
    let _ = srv_a.join();

    // Case B: connect_edge dialing a Scheduler SVID must fail.
    let (sched_tcp, sched_acc, _) = make_role_acceptor(
        &auth,
        td,
        "us-west",
        &SvidRole::scheduler("us-west", "sched-imposter"),
        now,
    );
    let sched_addr = sched_tcp.local_addr().unwrap();
    let srv_b =
        thread::spawn(move || accept_tcp_mtls_skipping_strays(&sched_tcp, &sched_acc, false));
    let err = connector
        .connect_edge(sched_addr, td)
        .expect_err("connect_edge must reject a Scheduler server SVID");
    assert!(matches!(err, ApiMtlsError::Transport(_)));
    let _ = srv_b.join();

    // Case C: connect_log dialing a Log SVID from a different region (us-east) must fail.
    let (east_tcp, east_acc, _) = make_role_acceptor(
        &auth,
        td,
        "us-west",
        &SvidRole::log("us-east", "shard-0", "log-east"),
        now,
    );
    let east_addr = east_tcp.local_addr().unwrap();
    let srv_c = thread::spawn(move || accept_tcp_mtls_skipping_strays(&east_tcp, &east_acc, false));
    let err = connector
        .connect_log(east_addr, td)
        .expect_err("connect_log must reject wrong-region Log SVID");
    assert!(matches!(err, ApiMtlsError::Transport(_)));
    let _ = srv_c.join();
}

// ============================================================================
// 2. ApiMtlsListener: accept_internal_peer, accept_edge, and rejections
// ============================================================================

#[test]
fn api_listener_accepts_authorized_internal_and_edge_peers_and_rejects_unauthorized() {
    let now = now_unix_secs();
    let td = "rvisor.internal";
    let region = "us-west";
    let auth = bootstrap_authority(td, now);
    let bundle = auth.trust_bundle_store();

    let api_id = SvidId::from_role(td, &SvidRole::api(region, "api-srv-1")).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).unwrap());

    // Empty allowed roles must be rejected at construction time.
    let empty_err = ApiMtlsListener::bind(
        loopback_ephemeral(),
        ApiMtlsConfig::new(td, Arc::clone(&api_resolver), bundle.clone()).with_allowed_roles([]),
    )
    .expect_err("empty allowed_roles must fail");
    assert!(matches!(empty_err, ApiMtlsError::EmptyAllowedRoles));

    // Bind via from_listener with default allowed internal roles [Edge, Scheduler, Api, Worker].
    let raw_tcp = TcpListener::bind(loopback_ephemeral()).unwrap();
    let listener = ApiMtlsListener::from_listener(
        raw_tcp,
        ApiMtlsConfig::new(td, api_resolver, bundle.clone()).with_region(region),
    )
    .expect("ApiMtlsListener::from_listener");
    let addr = listener.local_addr().unwrap();

    // Authorized internal peers: Edge, Scheduler, Api, Worker
    let edge_id = SvidId::from_role(td, &SvidRole::edge(region, "edge-1")).unwrap();
    let sched_id = SvidId::from_role(td, &SvidRole::scheduler(region, "sched-1")).unwrap();
    let peer_api_id = SvidId::from_role(td, &SvidRole::api(region, "api-2")).unwrap();
    let worker_id = SvidId::from_role(td, &SvidRole::worker(region, "worker-1")).unwrap();

    // Unauthorized peers:
    // - Log peer in same trust domain + region (not in default internal allowlist)
    // - Edge peer in foreign trust domain
    // - Edge peer in wrong region
    let log_id = SvidId::from_role(td, &SvidRole::log(region, "shard-0", "log-1")).unwrap();
    let foreign_auth = bootstrap_authority("foreign.internal", now);
    let foreign_edge_id =
        SvidId::from_role("foreign.internal", &SvidRole::edge(region, "edge-foreign")).unwrap();
    let east_edge_id = SvidId::from_role(td, &SvidRole::edge("us-east", "edge-east")).unwrap();

    let edge_conn = make_client_connector(&auth, &edge_id, td, bundle.clone(), now);
    let sched_conn = make_client_connector(&auth, &sched_id, td, bundle.clone(), now);
    let api_conn = make_client_connector(&auth, &peer_api_id, td, bundle.clone(), now);
    let worker_conn = make_client_connector(&auth, &worker_id, td, bundle.clone(), now);
    let log_conn = make_client_connector(&auth, &log_id, td, bundle.clone(), now);
    let foreign_conn =
        make_client_connector(&foreign_auth, &foreign_edge_id, td, bundle.clone(), now);
    let east_conn = make_client_connector(&auth, &east_edge_id, td, bundle, now);

    let srv = thread::spawn(move || {
        // 1. Accept 4 authorized internal peers (skipping any stray non-TLS probes)
        let mut accepted_roles = Vec::new();
        for _ in 0..4 {
            let (mut s, peer) = accept_api_internal_skipping_strays(&listener, true)
                .expect("accept authorized internal peer");
            let msg = read_framed(&mut s);
            write_framed(&mut s, &msg);
            accepted_roles.push((peer.role, peer.peer_id));
        }

        // 2. Reject 3 unauthorized internal peers (Log, foreign trust domain, wrong region),
        // skipping non-TLS strays so they are never miscounted as TLS peer rejections.
        for label in ["log", "foreign-td", "wrong-region"] {
            let res = accept_api_internal_skipping_strays(&listener, false);
            assert!(
                res.is_err(),
                "accept_internal_peer must reject unauthorized peer ({label})"
            );
        }

        // 3. accept_edge accepts Edge peer
        let (mut edge_stream, edge_peer) =
            accept_api_edge_skipping_strays(&listener, true).expect("accept_edge accepts Edge");
        assert_eq!(edge_peer.role, SvidRoleKind::Edge);
        assert_eq!(edge_peer.peer_id, "edge-1");
        let msg = read_framed(&mut edge_stream);
        assert_eq!(msg, b"edge-only-control");
        write_framed(&mut edge_stream, b"edge-ack");

        // 4. accept_edge rejects Worker peer (even though Worker is in internal allowed_roles)
        let worker_on_edge_res = accept_api_edge_skipping_strays(&listener, false);
        assert!(
            worker_on_edge_res.is_err(),
            "accept_edge must reject non-Edge peer (Worker)"
        );

        accepted_roles
    });

    // Inject a stray non-TLS Raft-magic probe before authorized accepts (#2274).
    send_stray_non_tls_probe(addr, b"RVRF\x00\x00\x00\x00\x00\x00\x00\x00");

    // Dial 4 authorized internal peers
    for (conn, payload) in [
        (&edge_conn, b"hello-edge".as_slice()),
        (&sched_conn, b"hello-sched".as_slice()),
        (&api_conn, b"hello-api".as_slice()),
        (&worker_conn, b"hello-worker".as_slice()),
    ] {
        let mut stream = conn.connect(addr, td).expect("authorized peer connects");
        write_framed(&mut stream, payload);
        assert_eq!(read_framed(&mut stream), payload);
    }

    // Inject another stray non-TLS probe right before unauthorized TLS rejections (#2274):
    // it must be ignored and NOT steal one of the 3 unauthorized peer refusal slots.
    send_stray_non_tls_probe(addr, b"RVRF\x01\x02\x03\x04\x05\x06\x07\x08");

    // Dial 3 unauthorized internal peers
    for bad_conn in [&log_conn, &foreign_conn, &east_conn] {
        if let Ok(mut s) = bad_conn.connect(addr, td) {
            let mut b = [0u8; 1];
            let _ = s.read(&mut b);
        }
    }

    // Inject a stray non-TLS probe right before accept_edge as well.
    send_stray_non_tls_probe(addr, b"RVRF\x09\x0a\x0b\x0c");

    // Dial accept_edge with authorized Edge peer
    let mut edge_client = edge_conn.connect(addr, td).expect("edge connects");
    write_framed(&mut edge_client, b"edge-only-control");
    assert_eq!(read_framed(&mut edge_client), b"edge-ack");

    // Dial accept_edge with unauthorized Worker peer
    if let Ok(mut s) = worker_conn.connect(addr, td) {
        let mut b = [0u8; 1];
        let _ = s.read(&mut b);
    }

    let accepted = srv.join().expect("server thread panicked");
    assert_eq!(
        accepted,
        vec![
            (SvidRoleKind::Edge, "edge-1".to_owned()),
            (SvidRoleKind::Scheduler, "sched-1".to_owned()),
            (SvidRoleKind::Api, "api-2".to_owned()),
            (SvidRoleKind::Worker, "worker-1".to_owned()),
        ]
    );
}

#[test]
fn verify_api_peer_unit_checks_all_error_variants() {
    let td = "rvisor.internal";
    let edge_svid = SvidId::from_role(td, &SvidRole::edge("us-west", "edge-1")).unwrap();
    let log_svid = SvidId::from_role(td, &SvidRole::log("us-west", "s0", "n0")).unwrap();
    let bad_path_svid = SvidId::new(td, "not/a/canonical/role");

    assert!(matches!(
        verify_api_peer(&edge_svid, td, Some("us-west"), &[]),
        Err(ApiMtlsError::EmptyAllowedRoles)
    ));
    assert!(matches!(
        verify_api_peer(
            &edge_svid,
            "other.internal",
            Some("us-west"),
            &[SvidRoleKind::Edge]
        ),
        Err(ApiMtlsError::TrustDomainMismatch { .. })
    ));
    assert!(matches!(
        verify_api_peer(&edge_svid, td, Some("us-east"), &[SvidRoleKind::Edge]),
        Err(ApiMtlsError::RegionMismatch { .. })
    ));
    assert!(matches!(
        verify_api_peer(&bad_path_svid, td, None, &[SvidRoleKind::Edge]),
        Err(ApiMtlsError::InvalidPeerRole { .. })
    ));
    assert!(matches!(
        verify_api_peer(&log_svid, td, Some("us-west"), &[SvidRoleKind::Edge]),
        Err(ApiMtlsError::UnauthorizedPeer {
            actual: SvidRoleKind::Log,
            ..
        })
    ));

    // When region is None, peers from any region in the trust domain are accepted.
    let verified = verify_api_peer(&edge_svid, td, None, &[SvidRoleKind::Edge]).unwrap();
    assert_eq!(verified.role, SvidRoleKind::Edge);
    assert_eq!(verified.region, "us-west");
    assert_eq!(verified.peer_id, "edge-1");
}

// ============================================================================
// 3. Zero-Downtime Hot Leaf Rotation on ApiMtlsListener & ApiMtlsConnector
// ============================================================================

#[test]
fn hot_leaf_rotation_on_listener_and_connector_preserves_open_streams() {
    let now = now_unix_secs();
    let td = "rvisor.internal";
    let region = "us-west";
    let auth = Arc::new(Mutex::new(bootstrap_authority(td, now)));
    let bundle = auth.lock().unwrap().trust_bundle_store();

    // Server side: ApiMtlsListener presenting api-srv-rot
    let srv_api_id = SvidId::from_role(td, &SvidRole::api(region, "api-srv-rot")).unwrap();
    let srv_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&srv_api_id, now - 60, 120)
        .unwrap();
    let srv_leaf_v1_der = srv_leaf_v1.cert_chain_der[0].as_ref().to_vec();
    let srv_resolver = Arc::new(RotatingSvidStore::new(&srv_leaf_v1).unwrap());

    let listener = Arc::new(
        ApiMtlsListener::bind(
            loopback_ephemeral(),
            ApiMtlsConfig::new(td, srv_resolver, bundle.clone())
                .with_region(region)
                .with_rotation_schedule(LeafRotationSchedule::new(0.5)),
        )
        .expect("bind ApiMtlsListener"),
    );
    let listener_addr = listener.local_addr().unwrap();

    // Client side: Edge client connecting to ApiMtlsListener
    let edge_id = SvidId::from_role(td, &SvidRole::edge(region, "edge-rot")).unwrap();
    let edge_conn = make_client_connector(&auth.lock().unwrap(), &edge_id, td, bundle.clone(), now);

    // Spawn SvidRotationWorker on ApiMtlsListener
    let srv_clock = Arc::new(AtomicI64::new(now - 30)); // < 50% of 120s TTL -> no rotation yet
    let srv_rotations = Arc::new(AtomicUsize::new(0));
    let _srv_worker = listener
        .spawn_rotation_worker_with_clock(
            Duration::from_millis(10),
            srv_leaf_v1,
            {
                let clock = Arc::clone(&srv_clock);
                move || clock.load(Ordering::Acquire)
            },
            {
                let auth_rot = Arc::clone(&auth);
                let id_rot = srv_api_id.clone();
                let rot_cnt = Arc::clone(&srv_rotations);
                move |issue_now| {
                    rot_cnt.fetch_add(1, Ordering::AcqRel);
                    auth_rot
                        .lock()
                        .unwrap()
                        .issue_leaf(&id_rot, issue_now - 10, 3600)
                }
            },
        )
        .expect("spawn listener rotation worker");

    let (tx1, rx1) = mpsc::channel();
    let (tx2, rx2) = mpsc::channel();
    let listener_srv = Arc::clone(&listener);
    let srv_thread = thread::spawn(move || {
        // Persistent connection 1 established BEFORE rotation
        let (mut s1, p1) =
            accept_api_edge_skipping_strays(&listener_srv, true).expect("accept edge s1");
        assert_eq!(p1.peer_id, "edge-rot");
        assert_eq!(read_framed(&mut s1), b"s1-pre-rotate");
        write_framed(&mut s1, b"s1-ok-pre");
        tx1.send(()).unwrap();

        // Connection 2 established AFTER SvidRotationWorker rotates leaf
        let (mut s2, _) =
            accept_api_edge_skipping_strays(&listener_srv, true).expect("accept edge s2");
        assert_eq!(read_framed(&mut s2), b"s2-post-worker-rotate");
        write_framed(&mut s2, b"s2-ok");

        // Connection 3 established AFTER direct rotate_leaf
        let (mut s3, _) =
            accept_api_edge_skipping_strays(&listener_srv, true).expect("accept edge s3");
        assert_eq!(read_framed(&mut s3), b"s3-post-direct-rotate");
        write_framed(&mut s3, b"s3-ok");

        // Original persistent stream s1 continues exchanging bytes cleanly
        rx2.recv().unwrap();
        assert_eq!(read_framed(&mut s1), b"s1-still-alive");
        write_framed(&mut s1, b"s1-ok-post");
    });

    // Establish persistent stream 1
    let mut c1 = edge_conn.connect(listener_addr, td).expect("connect c1");
    write_framed(&mut c1, b"s1-pre-rotate");
    assert_eq!(read_framed(&mut c1), b"s1-ok-pre");
    rx1.recv().unwrap();

    // Advance virtual clock past 50% TTL to trigger SvidRotationWorker
    srv_clock.store(now + 10, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while listener.leaf_rotations() == 0 {
        assert!(
            Instant::now() < deadline,
            "ApiMtlsListener SvidRotationWorker did not rotate leaf within 3s"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(srv_rotations.load(Ordering::Acquire) >= 1);

    // Stream 2 must observe the newly rotated server leaf cert
    let mut c2 = edge_conn.connect(listener_addr, td).expect("connect c2");
    write_framed(&mut c2, b"s2-post-worker-rotate");
    assert_eq!(read_framed(&mut c2), b"s2-ok");
    let (c2_tls, _) = c2.into_inner();
    let cert_after_worker = c2_tls.peer_certificates().unwrap()[0].as_ref().to_vec();
    assert_ne!(
        cert_after_worker, srv_leaf_v1_der,
        "new connection must observe rotated leaf certificate from listener SvidRotationWorker"
    );

    // Direct rotate_leaf on ApiMtlsListener
    let srv_leaf_v3 = auth
        .lock()
        .unwrap()
        .issue_leaf(&srv_api_id, now - 5, 3600)
        .unwrap();
    let srv_leaf_v3_der = srv_leaf_v3.cert_chain_der[0].as_ref().to_vec();
    listener
        .rotate_leaf(&srv_leaf_v3)
        .expect("listener direct rotate_leaf");
    assert_eq!(listener.leaf_rotations(), 2);

    let mut c3 = edge_conn.connect(listener_addr, td).expect("connect c3");
    write_framed(&mut c3, b"s3-post-direct-rotate");
    assert_eq!(read_framed(&mut c3), b"s3-ok");
    let (c3_tls, _) = c3.into_inner();
    let cert_after_direct = c3_tls.peer_certificates().unwrap()[0].as_ref().to_vec();
    assert_eq!(cert_after_direct, srv_leaf_v3_der);

    // Verify persistent stream c1 remained uninterrupted and retained v1 cert
    tx2.send(()).unwrap();
    write_framed(&mut c1, b"s1-still-alive");
    assert_eq!(read_framed(&mut c1), b"s1-ok-post");
    let (c1_tls, _) = c1.into_inner();
    assert_eq!(
        c1_tls.peer_certificates().unwrap()[0].as_ref(),
        srv_leaf_v1_der.as_slice()
    );
    srv_thread.join().expect("listener thread panicked");

    // ------------------------------------------------------------------------
    // Now verify hot leaf rotation on ApiMtlsConnector (worker + direct)
    // ------------------------------------------------------------------------
    let cli_api_id = SvidId::from_role(td, &SvidRole::api(region, "api-cli-rot")).unwrap();
    let cli_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&cli_api_id, now - 60, 120)
        .unwrap();
    let cli_leaf_v1_der = cli_leaf_v1.cert_chain_der[0].as_ref().to_vec();

    let connector = ApiMtlsConnector::new(
        ApiMtlsConfig::new(
            td,
            Arc::new(RotatingSvidStore::new(&cli_leaf_v1).unwrap()),
            bundle.clone(),
        )
        .with_region(region)
        .with_rotation_schedule(LeafRotationSchedule::new(0.5)),
    )
    .expect("build rotating ApiMtlsConnector");

    let cli_clock = Arc::new(AtomicI64::new(now - 30));
    let _cli_worker = connector
        .spawn_rotation_worker_with_clock(
            Duration::from_millis(10),
            cli_leaf_v1,
            {
                let clock = Arc::clone(&cli_clock);
                move || clock.load(Ordering::Acquire)
            },
            {
                let auth_rot = Arc::clone(&auth);
                let id_rot = cli_api_id.clone();
                move |issue_now| {
                    auth_rot
                        .lock()
                        .unwrap()
                        .issue_leaf(&id_rot, issue_now - 10, 3600)
                }
            },
        )
        .expect("spawn connector rotation worker");

    let (worker_tcp, worker_acc, _) = make_role_acceptor(
        &auth.lock().unwrap(),
        td,
        region,
        &SvidRole::worker(region, "worker-obs"),
        now,
    );
    let worker_addr = worker_tcp.local_addr().unwrap();

    let observer_thread = thread::spawn(move || -> Vec<Vec<u8>> {
        let mut seen_client_certs = Vec::with_capacity(3);
        for _ in 0..3 {
            let mut stream = accept_tcp_mtls_skipping_strays(&worker_tcp, &worker_acc, true)
                .expect("worker accept api");
            let msg = read_framed(&mut stream);
            write_framed(&mut stream, &msg);
            let (tls, _) = stream.into_inner();
            seen_client_certs.push(tls.peer_certificates().unwrap()[0].as_ref().to_vec());
        }
        seen_client_certs
    });

    // Conn 1: observes cli_leaf_v1
    let (mut w1, _) = connector.connect_worker(worker_addr, td).expect("conn 1");
    write_framed(&mut w1, b"c1");
    assert_eq!(read_framed(&mut w1), b"c1");

    // Trigger connector SvidRotationWorker
    cli_clock.store(now + 10, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while connector.leaf_rotations() == 0 {
        assert!(
            Instant::now() < deadline,
            "ApiMtlsConnector SvidRotationWorker did not rotate leaf within 3s"
        );
        thread::sleep(Duration::from_millis(10));
    }

    // Conn 2: observes rotated cert from SvidRotationWorker
    let (mut w2, _) = connector.connect_worker(worker_addr, td).expect("conn 2");
    write_framed(&mut w2, b"c2");
    assert_eq!(read_framed(&mut w2), b"c2");

    // Direct rotate_leaf on ApiMtlsConnector
    let cli_leaf_v3 = auth
        .lock()
        .unwrap()
        .issue_leaf(&cli_api_id, now - 5, 3600)
        .unwrap();
    let cli_leaf_v3_der = cli_leaf_v3.cert_chain_der[0].as_ref().to_vec();
    connector
        .rotate_leaf(&cli_leaf_v3)
        .expect("connector direct rotate_leaf");
    assert_eq!(connector.leaf_rotations(), 2);

    // Conn 3: observes cli_leaf_v3
    let (mut w3, _) = connector.connect_worker(worker_addr, td).expect("conn 3");
    write_framed(&mut w3, b"c3");
    assert_eq!(read_framed(&mut w3), b"c3");

    let seen_certs = observer_thread.join().expect("observer thread panicked");
    assert_eq!(seen_certs.len(), 3);
    assert_eq!(seen_certs[0], cli_leaf_v1_der);
    assert_ne!(
        seen_certs[1], cli_leaf_v1_der,
        "connector SvidRotationWorker must swap presented client leaf cert"
    );
    assert_eq!(seen_certs[2], cli_leaf_v3_der);
}
