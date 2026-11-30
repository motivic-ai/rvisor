#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_scheduler::{
    SchedulerMtlsConfig, SchedulerMtlsError, SchedulerMtlsListener, VerifiedSchedulerPeer,
    VerifiedWorkerPeer, WorkerMtlsConnector,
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
// 1. Valid Worker -> Scheduler mTLS 1.3 Handshake + SPIFFE Extraction + Framing
// ============================================================================

#[test]
fn valid_worker_to_scheduler_mtls_handshake_and_bidirectional_framing() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let sched_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-01"),
    )
    .unwrap();
    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "node-42")).unwrap();

    let sched_leaf = auth.issue_leaf(&sched_id, now - 60, 3600).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();

    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap());
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());

    let listener = SchedulerMtlsListener::bind(
        loopback_ephemeral(),
        SchedulerMtlsConfig::new("rvisor.internal", "us-west", sched_resolver, bundle.clone()),
    )
    .expect("bind scheduler mTLS listener");
    let addr = listener.local_addr().unwrap();

    let connector = WorkerMtlsConnector::new("rvisor.internal", "us-west", worker_resolver, bundle)
        .expect("build worker mTLS connector");

    let server_thread = thread::spawn(move || -> VerifiedWorkerPeer {
        let (mut stream, peer) = listener.accept().expect("scheduler accept worker");
        let req = read_framed(&mut stream);
        assert_eq!(req, b"RVSP:hello:node-42");
        write_framed(&mut stream, b"RVSP:welcome:sched-01");
        let req2 = read_framed(&mut stream);
        assert_eq!(req2, b"RVSP:heartbeat:1");
        write_framed(&mut stream, b"RVSP:ack:1");
        peer
    });

    let (mut client_stream, sched_peer) = connector.connect(addr).expect("worker connect");
    assert_eq!(
        sched_peer,
        VerifiedSchedulerPeer {
            spiffe_id: sched_id.clone(),
            spiffe_uri: "spiffe://rvisor.internal/region/us-west/scheduler/sched-01".to_owned(),
            scheduler_id: "sched-01".to_owned(),
            region: "us-west".to_owned(),
            trust_domain: "rvisor.internal".to_owned(),
        }
    );

    write_framed(&mut client_stream, b"RVSP:hello:node-42");
    assert_eq!(read_framed(&mut client_stream), b"RVSP:welcome:sched-01");
    write_framed(&mut client_stream, b"RVSP:heartbeat:1");
    assert_eq!(read_framed(&mut client_stream), b"RVSP:ack:1");

    let worker_peer = server_thread.join().expect("server thread panicked");
    assert_eq!(
        worker_peer,
        VerifiedWorkerPeer {
            spiffe_id: worker_id,
            spiffe_uri: "spiffe://rvisor.internal/region/us-west/worker/node-42".to_owned(),
            node_id: "node-42".to_owned(),
            region: "us-west".to_owned(),
            trust_domain: "rvisor.internal".to_owned(),
            role: SvidRoleKind::Worker,
        }
    );
}

// ============================================================================
// 2. Wrong Role Rejected (and Optional Control-Plane Role Allowed When Configured)
// ============================================================================

#[test]
fn wrong_client_role_rejected_by_default_and_allowed_when_configured() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let sched_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .unwrap();
    let api_id = SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap();

    let sched_leaf = auth.issue_leaf(&sched_id, now - 60, 3600).unwrap();
    let api_leaf = auth.issue_leaf(&api_id, now - 60, 3600).unwrap();

    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap());
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).unwrap());

    // Default scheduler listener only allows Worker peers -> Api must be rejected.
    let strict_listener = SchedulerMtlsListener::bind(
        loopback_ephemeral(),
        SchedulerMtlsConfig::new(
            "rvisor.internal",
            "us-west",
            Arc::clone(&sched_resolver),
            bundle.clone(),
        ),
    )
    .unwrap();
    let strict_addr = strict_listener.local_addr().unwrap();

    let api_connector = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::clone(&api_resolver),
        bundle.clone(),
    )
    .unwrap();

    let server_thread = thread::spawn(move || strict_listener.accept());
    let client_res = api_connector.connect(strict_addr);
    let server_res = server_thread.join().expect("server thread panicked");
    assert!(
        server_res.is_err(),
        "scheduler listener must reject Api SVID when only Worker role is allowed"
    );
    // Client may fail during handshake or on first read/write after server sends TLS alert.
    if let Ok((mut s, _)) = client_res {
        let mut buf = [0u8; 1];
        assert!(
            s.read(&mut buf).is_err() || s.read(&mut buf).unwrap_or(0) == 0,
            "rejected peer stream must not remain usable"
        );
    }

    // When Api role is explicitly added, the same Api client is accepted cleanly.
    let permissive_listener = SchedulerMtlsListener::bind(
        loopback_ephemeral(),
        SchedulerMtlsConfig::new("rvisor.internal", "us-west", sched_resolver, bundle.clone())
            .with_additional_role(SvidRoleKind::Api),
    )
    .unwrap();
    let permissive_addr = permissive_listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (_stream, peer) = permissive_listener.accept().expect("accept api peer");
        peer
    });
    let (_client_stream, _sched_peer) = api_connector
        .connect(permissive_addr)
        .expect("api peer connects when explicitly allowed");
    let peer = server_thread.join().expect("server thread panicked");
    assert_eq!(peer.role, SvidRoleKind::Api);
    assert_eq!(peer.node_id, "api-1");
}

// ============================================================================
// 3. Wrong Region, Wrong Trust Domain, Untrusted CA, and Wrong Server Role Rejected
// ============================================================================

#[test]
fn wrong_region_trust_domain_and_untrusted_ca_are_rejected() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    let sched_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .unwrap();
    let sched_leaf = auth.issue_leaf(&sched_id, now - 60, 3600).unwrap();
    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf).unwrap());

    let listener = SchedulerMtlsListener::bind(
        loopback_ephemeral(),
        SchedulerMtlsConfig::new("rvisor.internal", "us-west", sched_resolver, bundle.clone()),
    )
    .unwrap();
    let addr = listener.local_addr().unwrap();

    // Case A: Wrong region (us-east worker dialing us-west scheduler)
    let wrong_region_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-east", "w-east")).unwrap();
    let wrong_region_leaf = auth.issue_leaf(&wrong_region_id, now - 60, 3600).unwrap();
    let wrong_region_conn = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&wrong_region_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();

    // Case B: Wrong trust domain (other.internal worker)
    let other_td_auth = bootstrap_authority("other.internal", now);
    let other_td_id =
        SvidId::from_role("other.internal", &SvidRole::worker("us-west", "w-other")).unwrap();
    let other_td_leaf = other_td_auth
        .issue_leaf(&other_td_id, now - 60, 3600)
        .unwrap();
    let other_td_conn = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&other_td_leaf).unwrap()),
        bundle.clone(),
    )
    .unwrap();

    // Case C: Untrusted CA (different TwoLoopAuthority for same trust domain)
    let rogue_auth = bootstrap_authority("rvisor.internal", now);
    let rogue_worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-rogue")).unwrap();
    let rogue_leaf = rogue_auth
        .issue_leaf(&rogue_worker_id, now - 60, 3600)
        .unwrap();
    let rogue_conn = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&rogue_leaf).unwrap()),
        bundle,
    )
    .unwrap();

    let server_thread = thread::spawn(move || {
        let mut results = Vec::with_capacity(3);
        for _ in 0..3 {
            results.push(listener.accept());
        }
        results
    });

    for connector in [&wrong_region_conn, &other_td_conn, &rogue_conn] {
        if let Ok((mut s, _)) = connector.connect(addr) {
            let mut b = [0u8; 1];
            let _ = s.read(&mut b);
        }
    }

    let results = server_thread.join().expect("server thread panicked");
    assert_eq!(results.len(), 3);
    for (idx, res) in results.into_iter().enumerate() {
        assert!(
            res.is_err(),
            "rejected case #{idx} must fail on server accept"
        );
    }
}

#[test]
fn worker_connector_rejects_non_scheduler_server_svid() {
    let now = now_unix_secs();
    let auth = bootstrap_authority("rvisor.internal", now);
    let bundle = auth.trust_bundle_store();

    // Imposter server presents an Api SVID instead of Scheduler.
    let imposter_id =
        SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap();
    let imposter_leaf = auth.issue_leaf(&imposter_id, now - 60, 3600).unwrap();
    let imposter_resolver = Arc::new(RotatingSvidStore::new(&imposter_leaf).unwrap());

    let imposter_cfg = build_mtls_server_config(
        imposter_resolver,
        bundle.clone(),
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let imposter_acceptor =
        MtlsTcpAcceptor::new(imposter_cfg).with_handshake_timeout(Duration::from_secs(5));
    let tcp_listener = TcpListener::bind(loopback_ephemeral()).unwrap();
    let addr = tcp_listener.local_addr().unwrap();

    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-1")).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let worker_connector = WorkerMtlsConnector::new(
        "rvisor.internal",
        "us-west",
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        bundle,
    )
    .unwrap();

    let server_thread = thread::spawn(move || {
        let (tcp, _) = tcp_listener.accept().unwrap();
        imposter_acceptor.accept(tcp)
    });

    let err = worker_connector
        .connect(addr)
        .expect_err("worker connector must reject non-Scheduler server SVID");
    assert!(matches!(err, SchedulerMtlsError::Transport(_)));
    let _ = server_thread.join();
}

// ============================================================================
// 4. Zero-Downtime Hot Leaf Rotation (Direct + SvidRotationWorker)
// ============================================================================

#[test]
fn hot_leaf_rotation_preserves_open_stream_and_updates_new_connections() {
    let now = now_unix_secs();
    let auth = Arc::new(Mutex::new(bootstrap_authority("rvisor.internal", now)));
    let bundle = auth.lock().unwrap().trust_bundle_store();

    let sched_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-rot"),
    )
    .unwrap();
    let worker_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::worker("us-west", "worker-rot"),
    )
    .unwrap();

    let sched_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&sched_id, now - 60, 120)
        .unwrap();
    let sched_leaf_v1_der = sched_leaf_v1.cert_chain_der[0].as_ref().to_vec();
    let worker_leaf_v1 = auth
        .lock()
        .unwrap()
        .issue_leaf(&worker_id, now - 60, 3600)
        .unwrap();

    let sched_resolver = Arc::new(RotatingSvidStore::new(&sched_leaf_v1).unwrap());
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf_v1).unwrap());

    let listener = Arc::new(
        SchedulerMtlsListener::bind(
            loopback_ephemeral(),
            SchedulerMtlsConfig::new("rvisor.internal", "us-west", sched_resolver, bundle.clone())
                .with_rotation_schedule(LeafRotationSchedule::new(0.5)),
        )
        .unwrap(),
    );
    let addr = listener.local_addr().unwrap();

    let connector =
        WorkerMtlsConnector::new("rvisor.internal", "us-west", worker_resolver, bundle).unwrap();

    // Verify background SvidRotationWorker + direct rotate_leaf while a stream remains open.
    let clock = Arc::new(AtomicI64::new(now - 30)); // < 50% of 120s TTL -> no rotation yet
    let rotations = Arc::new(AtomicUsize::new(0));
    let auth_rot = Arc::clone(&auth);
    let sched_id_rot = sched_id.clone();
    let clock_rot = Arc::clone(&clock);
    let rotations_rot = Arc::clone(&rotations);

    let _worker_guard = listener
        .spawn_rotation_worker_with_clock(
            Duration::from_millis(10),
            sched_leaf_v1,
            move || clock_rot.load(Ordering::Acquire),
            move |issue_now| {
                rotations_rot.fetch_add(1, Ordering::AcqRel);
                auth_rot
                    .lock()
                    .unwrap()
                    .issue_leaf(&sched_id_rot, issue_now - 10, 3600)
            },
        )
        .expect("spawn rotation worker");

    let (tx1, rx1) = mpsc::channel();
    let (tx2, rx2) = mpsc::channel();
    let listener_srv2 = Arc::clone(&listener);
    let srv2 = thread::spawn(move || {
        let (mut s1, p1) = listener_srv2.accept().expect("accept persistent conn");
        assert_eq!(p1.node_id, "worker-rot");
        assert_eq!(read_framed(&mut s1), b"msg-1-pre-rotate");
        write_framed(&mut s1, b"ok-1");
        tx1.send(()).unwrap();

        // Accept new connection after background rotation while s1 remains open!
        let (mut s2, p2) = listener_srv2.accept().expect("accept post-rotate conn");
        assert_eq!(p2.node_id, "worker-rot");
        assert_eq!(read_framed(&mut s2), b"msg-2-post-rotate");
        write_framed(&mut s2, b"ok-2");

        // Now exchange another frame on the original s1 stream after rotation!
        rx2.recv().unwrap();
        assert_eq!(read_framed(&mut s1), b"msg-1-still-alive");
        write_framed(&mut s1, b"ok-1-still-alive");
    });

    // Establish persistent stream 1 before rotation.
    let (mut c1, _) = connector.connect(addr).expect("connect persistent stream");
    write_framed(&mut c1, b"msg-1-pre-rotate");
    assert_eq!(read_framed(&mut c1), b"ok-1");
    rx1.recv().unwrap();

    // Advance virtual clock past the 50% renewal threshold (now - 60 + 60 = now).
    clock.store(now + 10, Ordering::Release);
    let deadline = Instant::now() + Duration::from_secs(3);
    while listener.leaf_rotations() == 0 {
        assert!(
            Instant::now() < deadline,
            "SvidRotationWorker did not rotate leaf within 3s"
        );
        thread::sleep(Duration::from_millis(10));
    }
    assert!(rotations.load(Ordering::Acquire) >= 1);

    // Dial fresh stream 2 and verify it observes the newly rotated server leaf certificate.
    let (mut c2, _) = connector.connect(addr).expect("connect post-rotate stream");
    write_framed(&mut c2, b"msg-2-post-rotate");
    assert_eq!(read_framed(&mut c2), b"ok-2");
    let (c2_tls, _) = c2.into_inner();
    let cert_after_worker = c2_tls.peer_certificates().unwrap()[0].as_ref().to_vec();
    assert_ne!(
        cert_after_worker, sched_leaf_v1_der,
        "new connection must observe rotated leaf certificate from SvidRotationWorker"
    );

    // Also verify direct `rotate_leaf` swaps cleanly while c1 stays uninterrupted.
    let sched_leaf_v3 = auth
        .lock()
        .unwrap()
        .issue_leaf(&sched_id, now - 5, 3600)
        .unwrap();
    let sched_leaf_v3_der = sched_leaf_v3.cert_chain_der[0].as_ref().to_vec();
    listener
        .rotate_leaf(&sched_leaf_v3)
        .expect("direct rotate_leaf");
    assert_ne!(sched_leaf_v3_der, cert_after_worker);

    // Original stream c1 continues exchanging bytes without interruption!
    tx2.send(()).unwrap();
    write_framed(&mut c1, b"msg-1-still-alive");
    assert_eq!(read_framed(&mut c1), b"ok-1-still-alive");

    let (c1_tls, _) = c1.into_inner();
    let cert_on_c1 = c1_tls.peer_certificates().unwrap()[0].as_ref().to_vec();
    assert_eq!(
        cert_on_c1, sched_leaf_v1_der,
        "pre-rotation stream retains its original handshake certificate"
    );

    srv2.join().expect("server thread panicked");
}
