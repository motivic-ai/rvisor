#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_membership::{
    MembershipMtlsConfig, MembershipMtlsConnector, MembershipMtlsError, MembershipMtlsListener,
    MembershipPeerRole, VerifiedMembershipPeer,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafRotationSchedule, MtlsTcpAcceptor,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_server_config, now_unix_secs,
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

// ============================================================================
// 1. All 5 Canonical Roles -> Membership mTLS 1.3 Handshakes & Framing
// ============================================================================

#[test]
fn all_five_canonical_peer_roles_handshake_with_membership() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let server_id =
        SvidId::from_role("rvisor.internal", &SvidRole::membership("us-west", "mem-1")).unwrap();
    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());

    let listener = MembershipMtlsListener::bind(
        loopback_ephemeral(),
        MembershipMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            server_resolver,
            bundle.clone(),
        ),
    )
    .expect("bind membership mTLS listener");
    let addr = listener.local_addr().unwrap();

    let peers = [
        (
            SvidRole::membership("us-west", "mem-2"),
            MembershipPeerRole::Membership,
            "mem-2",
        ),
        (
            SvidRole::scheduler("us-west", "sched-1"),
            MembershipPeerRole::Scheduler,
            "sched-1",
        ),
        (
            SvidRole::autoscaler("us-west", "auto-1"),
            MembershipPeerRole::Autoscaler,
            "auto-1",
        ),
        (
            SvidRole::api("us-west", "api-1"),
            MembershipPeerRole::Api,
            "api-1",
        ),
        (
            SvidRole::worker("us-west", "w-99"),
            MembershipPeerRole::Worker,
            "w-99",
        ),
    ];

    let server_thread = thread::spawn(move || -> Vec<VerifiedMembershipPeer> {
        let mut accepted = Vec::with_capacity(5);
        for _ in 0..5 {
            let (mut stream, peer) = listener.accept().expect("membership accept");
            let ping = read_framed(&mut stream);
            assert_eq!(ping, format!("RVMB:ping:{}", peer.peer_id).as_bytes());
            write_framed(
                &mut stream,
                format!("RVMB:pong:{}", peer.peer_id).as_bytes(),
            );
            accepted.push(peer);
        }
        accepted
    });

    for (role, _expected_role, id) in &peers {
        let client_id = SvidId::from_role("rvisor.internal", role).unwrap();
        let client_leaf = auth.issue_leaf(&client_id, now - 60, 3600).unwrap();
        let connector = MembershipMtlsConnector::new(
            "rvisor.internal",
            "us-west",
            Arc::new(RotatingSvidStore::new(&client_leaf).unwrap()),
            bundle.clone(),
        )
        .unwrap();

        let (mut stream, server_peer) = connector.connect(addr).expect("connect to membership");
        assert_eq!(
            server_peer,
            VerifiedMembershipPeer {
                spiffe_id: server_id.clone(),
                spiffe_uri: "spiffe://rvisor.internal/region/us-west/membership/mem-1".to_owned(),
                role: MembershipPeerRole::Membership,
                peer_id: "mem-1".to_owned(),
                region: "us-west".to_owned(),
                trust_domain: "rvisor.internal".to_owned(),
            }
        );

        write_framed(&mut stream, format!("RVMB:ping:{id}").as_bytes());
        assert_eq!(
            read_framed(&mut stream),
            format!("RVMB:pong:{id}").as_bytes()
        );
    }

    let accepted = server_thread.join().expect("server thread panicked");
    assert_eq!(accepted.len(), 5);
    for (peer, (_, expected_role, expected_id)) in accepted.iter().zip(peers.iter()) {
        assert_eq!(peer.role, *expected_role);
        assert_eq!(peer.peer_id, *expected_id);
        assert_eq!(peer.region, "us-west");
        assert_eq!(peer.trust_domain, "rvisor.internal");
    }
}

// ============================================================================
// 2. Disallowed Role, Wrong Region, Wrong Trust Domain, and Untrusted CA Rejected
// ============================================================================

#[test]
fn disallowed_role_wrong_region_and_untrusted_ca_are_rejected() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let server_id =
        SvidId::from_role("rvisor.internal", &SvidRole::membership("us-west", "mem-1")).unwrap();
    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());

    // Restrict listener to only Membership + Scheduler peers.
    let listener = MembershipMtlsListener::bind(
        loopback_ephemeral(),
        MembershipMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            server_resolver,
            bundle.clone(),
        )
        .with_allowed_roles([
            MembershipPeerRole::Membership,
            MembershipPeerRole::Scheduler,
        ]),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    // Case 1: Worker role is not in [Membership, Scheduler] allowlist.
    let worker_leaf = auth
        .issue_leaf(
            &SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-1")).unwrap(),
            now - 60,
            3600,
        )
        .unwrap();
    let worker_conn = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();

    // Case 2: Edge role is never a membership peer role.
    let edge_leaf = auth
        .issue_leaf(
            &SvidId::from_role("rvisor.internal", &SvidRole::edge("us-west", "edge-1")).unwrap(),
            now - 60,
            3600,
        )
        .unwrap();
    let edge_conn = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();

    // Case 3: Scheduler from wrong region (eu-central).
    let wrong_region_leaf = auth
        .issue_leaf(
            &SvidId::from_role("rvisor.internal", &SvidRole::scheduler("eu-central", "s-1"))
                .unwrap(),
            now - 60,
            3600,
        )
        .unwrap();
    let wrong_region_conn = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&wrong_region_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();

    // Case 4: Untrusted CA issuing a Scheduler SVID in us-west.
    let rogue_auth = bootstrap_authority("rvisor.internal", now);
    let rogue_leaf = rogue_auth
        .issue_leaf(
            &SvidId::from_role(
                "rvisor.internal",
                &SvidRole::scheduler("us-west", "s-rogue"),
            )
            .unwrap(),
            now - 60,
            3600,
        )
        .unwrap();
    let rogue_conn = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&rogue_leaf).unwrap()),
        bundle,
    )
    .unwrap();

    let server_thread = thread::spawn(move || {
        let mut results = Vec::with_capacity(4);
        for _ in 0..4 {
            results.push(listener.accept());
        }
        results
    });

    for conn in [&worker_conn, &edge_conn, &wrong_region_conn, &rogue_conn] {
        if let Ok((mut s, _)) = conn.connect(addr) {
            let mut b = [0u8; 1];
            let _ = s.read(&mut b);
        }
    }

    let results = server_thread.join().expect("server thread panicked");
    assert_eq!(results.len(), 4);
    for (idx, res) in results.into_iter().enumerate() {
        assert!(
            res.is_err(),
            "membership server must reject unauthorized peer case #{idx}"
        );
    }
}

// ============================================================================
// 3. Wrong Server SPIFFE URI Rejected on MembershipMtlsConnector::connect
// ============================================================================

#[test]
fn membership_connector_rejects_non_membership_server_svid() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    // Imposter server presents a Scheduler SVID instead of Membership.
    let imposter_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .unwrap();
    let imposter_leaf = auth.issue_leaf(&imposter_id, now - 60, 3600).unwrap();
    let imposter_cfg = build_mtls_server_config(
        Arc::new(RotatingSvidStore::new(&imposter_leaf).unwrap()),
        bundle.clone(),
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Api]),
    )
    .unwrap();
    let imposter_acceptor =
        MtlsTcpAcceptor::new(imposter_cfg).with_handshake_timeout(Duration::from_secs(5));
    let tcp_listener = TcpListener::bind(loopback_ephemeral()).unwrap();
    let addr = tcp_listener.local_addr().unwrap();

    let api_leaf = auth
        .issue_leaf(
            &SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap(),
            now - 60,
            3600,
        )
        .unwrap();
    let connector = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&api_leaf).unwrap()),
        bundle,
    )
    .unwrap();

    let server_thread = thread::spawn(move || {
        let (tcp, _) = tcp_listener.accept().unwrap();
        imposter_acceptor.accept(tcp)
    });

    let err = connector
        .connect(addr)
        .expect_err("membership connector must reject non-Membership server SVID");
    assert!(matches!(err, MembershipMtlsError::Transport(_)));
    let _ = server_thread.join();
}

// ============================================================================
// 4. Hot Leaf Rotation Zero-Downtime Test
// ============================================================================

#[test]
fn hot_leaf_rotation_preserves_open_stream_and_updates_new_connections() {
    let now = now_unix_secs();
    let auth = Arc::new(Mutex::new(bootstrap_authority("rvisor.internal", now)));
    let bundle = auth.lock().unwrap().trust_bundle_store();

    let server_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::membership("us-west", "mem-rot"),
    )
    .unwrap();
    let client_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-rot"),
    )
    .unwrap();

    let server_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&server_id, now - 60, 120)
        .unwrap();
    let server_leaf_v1_der = server_leaf_v1.cert_chain_der[0].as_ref().to_vec();
    let client_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&client_id, now - 60, 3600)
        .unwrap();

    let listener = Arc::new(
        MembershipMtlsListener::bind(
            loopback_ephemeral(),
            MembershipMtlsConfig::new(
                "rvisor.internal",
                "us-west",
                Arc::new(RotatingSvidStore::new(&server_leaf_v1).unwrap()),
                bundle.clone(),
            )
            .with_rotation_schedule(LeafRotationSchedule::new(0.5)),
        )
        .unwrap(),
    );
    let addr = listener.local_addr().unwrap();

    let connector = MembershipMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&client_leaf_v1).unwrap()),
        bundle,
    )
    .unwrap();

    let clock = Arc::new(AtomicI64::new(now - 30));
    let rotations = Arc::new(AtomicUsize::new(0));
    let auth_rot = Arc::clone(&auth);
    let server_id_rot = server_id.clone();
    let clock_rot = Arc::clone(&clock);
    let rotations_rot = Arc::clone(&rotations);

    let _rot_guard = listener
        .spawn_rotation_worker_with_clock(
            Duration::from_millis(10),
            server_leaf_v1,
            move || clock_rot.load(Ordering::Acquire),
            move |issue_now| {
                rotations_rot.fetch_add(1, Ordering::AcqRel);
                auth_rot
                    .lock()
                    .unwrap()
                    .issue_leaf(&server_id_rot, issue_now - 10, 3600)
            },
        )
        .expect("spawn rotation worker");

    let (tx1, rx1) = mpsc::channel();
    let (tx2, rx2) = mpsc::channel();
    let listener_srv = Arc::clone(&listener);
    let server_thread = thread::spawn(move || {
        let (mut s1, p1) = listener_srv.accept().expect("accept conn 1");
        assert_eq!(p1.role, MembershipPeerRole::Scheduler);
        assert_eq!(read_framed(&mut s1), b"pre-rotate");
        write_framed(&mut s1, b"ack-pre");
        tx1.send(()).unwrap();

        let (mut s2, p2) = listener_srv.accept().expect("accept conn 2");
        assert_eq!(p2.role, MembershipPeerRole::Scheduler);
        assert_eq!(read_framed(&mut s2), b"post-rotate");
        write_framed(&mut s2, b"ack-post");

        rx2.recv().unwrap();
        assert_eq!(read_framed(&mut s1), b"still-open");
        write_framed(&mut s1, b"ack-still-open");
    });

    // Connection 1 established before leaf rotation.
    let (mut c1, _) = connector.connect(addr).expect("connect conn 1");
    write_framed(&mut c1, b"pre-rotate");
    assert_eq!(read_framed(&mut c1), b"ack-pre");
    rx1.recv().unwrap();

    // Advance virtual clock to trigger SvidRotationWorker.
    clock.store(now + 10, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while listener.leaf_rotations() == 0 {
        assert!(
            Instant::now() < deadline,
            "SvidRotationWorker did not rotate membership leaf within 3s"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(rotations.load(Ordering::Acquire) >= 1);

    // Connection 2 observes rotated leaf certificate immediately.
    let (mut c2, _) = connector.connect(addr).expect("connect conn 2");
    write_framed(&mut c2, b"post-rotate");
    assert_eq!(read_framed(&mut c2), b"ack-post");
    let (c2_tls, _) = c2.into_inner();
    let cert_after = c2_tls.peer_certificates().unwrap()[0].as_ref().to_vec();
    assert_ne!(
        cert_after, server_leaf_v1_der,
        "new membership connection must observe rotated leaf certificate"
    );

    // Direct rotate_leaf also works without interrupting c1.
    let leaf_v3 = auth
        .lock()
        .unwrap()
        .issue_leaf(&server_id, now - 5, 3600)
        .unwrap();
    listener.rotate_leaf(&leaf_v3).expect("direct rotate_leaf");

    // Connection 1 continues exchanging bytes uninterrupted.
    tx2.send(()).unwrap();
    write_framed(&mut c1, b"still-open");
    assert_eq!(read_framed(&mut c1), b"ack-still-open");
    let (c1_tls, _) = c1.into_inner();
    assert_eq!(
        c1_tls.peer_certificates().unwrap()[0].as_ref(),
        server_leaf_v1_der.as_slice()
    );

    server_thread.join().expect("server thread panicked");
}
