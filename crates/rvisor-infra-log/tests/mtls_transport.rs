#![forbid(unsafe_code)]

use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::{
    LogMtlsConfig, LogMtlsConnector, LogMtlsError, LogMtlsListener, LogPeerRole, VerifiedLogPeer,
    verify_log_peer,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafRotationSchedule, MtlsTcpAcceptor,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_server_config, now_unix_secs,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west";
const SHARD_0: &str = "shard-0";
const SHARD_1: &str = "shard-1";

fn bootstrap_authority(trust_domain: &str, now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        trust_domain,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_resolver(
    auth: &TwoLoopAuthority,
    trust_domain: &str,
    role: &SvidRole,
    now: i64,
    ttl_secs: i64,
) -> (SvidId, rvisor_infra_svid::LeafSvid, Arc<RotatingSvidStore>) {
    let id = SvidId::from_role(trust_domain, role).expect("valid SvidId");
    let leaf = auth
        .issue_leaf(&id, now - 60, ttl_secs)
        .expect("issue leaf SVID");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("create RotatingSvidStore"));
    (id, leaf, resolver)
}

fn write_frame<W: Write>(stream: &mut W, payload: &[u8]) -> io::Result<()> {
    let len = u32::try_from(payload.len()).expect("frame fits in u32");
    stream.write_all(&len.to_be_bytes())?;
    stream.write_all(payload)?;
    stream.flush()
}

fn read_frame<R: Read>(stream: &mut R) -> io::Result<Vec<u8>> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf)?;
    let len = u32::from_be_bytes(len_buf) as usize;
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload)?;
    Ok(payload)
}

// ============================================================================
// 1. Valid Raft Peer (Same Shard) & All Control-Plane + Worker Clients
// ============================================================================

#[test]
fn valid_raft_peer_and_all_control_plane_clients_handshake_and_frame() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();

    let (server_id, _server_leaf, server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        now,
        3600,
    );

    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, REGION, server_resolver, bundle.clone())
        .with_expected_shard(SHARD_0)
        .with_allowed_roles(LogPeerRole::all());
    let listener = LogMtlsListener::bind("127.0.0.1:0", cfg).expect("bind LogMtlsListener");
    let addr = listener.local_addr().expect("local_addr");

    let cases: Vec<(SvidRole, LogPeerRole, &str, Option<&str>)> = vec![
        (
            SvidRole::log(REGION, SHARD_0, "node-2"),
            LogPeerRole::Log,
            "node-2",
            Some(SHARD_0),
        ),
        (
            SvidRole::scheduler(REGION, "sched-1"),
            LogPeerRole::Scheduler,
            "sched-1",
            None,
        ),
        (
            SvidRole::api(REGION, "api-1"),
            LogPeerRole::Api,
            "api-1",
            None,
        ),
        (
            SvidRole::autoscaler(REGION, "auto-1"),
            LogPeerRole::Autoscaler,
            "auto-1",
            None,
        ),
        (
            SvidRole::membership(REGION, "memb-1"),
            LogPeerRole::Membership,
            "memb-1",
            None,
        ),
        (
            SvidRole::worker(REGION, "worker-7"),
            LogPeerRole::Worker,
            "worker-7",
            None,
        ),
    ];

    let count = cases.len();
    let server_handle = thread::spawn(move || -> Vec<VerifiedLogPeer> {
        let mut observed = Vec::with_capacity(count);
        for _ in 0..count {
            let (mut stream, peer, _remote) = listener.accept().expect("accept valid peer");
            let req = read_frame(&mut stream).expect("server read frame");
            let mut resp = b"ack:".to_vec();
            resp.extend_from_slice(&req);
            write_frame(&mut stream, &resp).expect("server write frame");
            observed.push(peer);
        }
        observed
    });

    for (role, expected_role, expected_peer_id, expected_shard) in &cases {
        let (client_id, _leaf, client_resolver) =
            issue_resolver(&auth, TRUST_DOMAIN, role, now, 3600);
        let connector = LogMtlsConnector::new(
            TRUST_DOMAIN,
            REGION,
            Some(SHARD_0.to_owned()),
            client_resolver,
            bundle.clone(),
        )
        .expect("build LogMtlsConnector");

        let (mut stream, server_peer) = connector.connect(addr).expect("connect to log server");
        assert_eq!(server_peer.spiffe_id, server_id);
        assert_eq!(server_peer.spiffe_uri, server_id.to_spiffe_uri());
        assert_eq!(server_peer.role, LogPeerRole::Log);
        assert_eq!(server_peer.peer_id, "node-1");
        assert_eq!(server_peer.shard.as_deref(), Some(SHARD_0));
        assert_eq!(server_peer.region, REGION);
        assert_eq!(server_peer.trust_domain, TRUST_DOMAIN);

        let payload = format!("hello-from-{expected_role}-{expected_peer_id}");
        write_frame(&mut stream, payload.as_bytes()).expect("client write frame");
        let reply = read_frame(&mut stream).expect("client read frame");
        assert_eq!(reply, format!("ack:{payload}").as_bytes());
        assert_eq!(client_id.trust_domain, TRUST_DOMAIN);
        let _ = expected_shard;
    }

    let observed_peers = server_handle.join().expect("server thread panicked");
    assert_eq!(observed_peers.len(), cases.len());
    for (peer, (_, expected_role, expected_peer_id, expected_shard)) in
        observed_peers.iter().zip(cases.iter())
    {
        assert_eq!(peer.role, *expected_role);
        assert_eq!(peer.peer_id, *expected_peer_id);
        assert_eq!(peer.shard.as_deref(), *expected_shard);
        assert_eq!(peer.region, REGION);
        assert_eq!(peer.trust_domain, TRUST_DOMAIN);
    }
}

// ============================================================================
// 2. Cross-Shard Raft Peer Rejected with ShardMismatch
// ============================================================================

#[test]
fn cross_shard_raft_peer_is_rejected_with_shard_mismatch() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();

    let (_server_id, _server_leaf, server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        now,
        3600,
    );
    let (_rogue_id, _rogue_leaf, rogue_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_1, "node-9"),
        now,
        3600,
    );

    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, REGION, server_resolver, bundle.clone())
        .with_expected_shard(SHARD_0)
        .with_allowed_roles(LogPeerRole::raft_peers_only());
    let listener = LogMtlsListener::bind("127.0.0.1:0", cfg).expect("bind listener");
    let addr = listener.local_addr().unwrap();

    let server_handle = thread::spawn(move || listener.accept());

    // Rogue Raft peer from shard-1 dials shard-0 listener.
    let connector = LogMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Some(SHARD_0.to_owned()),
        rogue_resolver,
        bundle,
    )
    .expect("build connector");
    let _client_conn = connector.connect(addr);

    let err = server_handle
        .join()
        .expect("server panicked")
        .expect_err("cross-shard Log peer must be rejected");
    match err {
        LogMtlsError::ShardMismatch { expected, actual } => {
            assert_eq!(expected, SHARD_0);
            assert_eq!(actual, SHARD_1);
        }
        other => panic!("expected ShardMismatch, got {other:?}"),
    }
}

// ============================================================================
// 3. Disallowed Role, Wrong Region, Wrong Trust Domain, Untrusted CA
// ============================================================================

#[test]
fn disallowed_role_wrong_region_wrong_trust_domain_and_untrusted_ca_rejected() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();

    let (_server_id, _server_leaf, server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        now,
        3600,
    );

    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, REGION, server_resolver, bundle.clone())
        .with_expected_shard(SHARD_0)
        .with_allowed_roles(LogPeerRole::raft_peers_only());
    let listener = LogMtlsListener::bind("127.0.0.1:0", cfg).expect("bind raft-only listener");
    let addr = listener.local_addr().unwrap();

    // Case A: Disallowed role (Worker connecting to raft_peers_only listener).
    let (_, _, worker_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::worker(REGION, "w-1"),
        now,
        3600,
    );
    // Case B: Wrong region (Log peer from us-east).
    let (_, _, wrong_region_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log("us-east", SHARD_0, "node-2"),
        now,
        3600,
    );
    // Case C: Wrong trust domain (different trust domain CA, but client trusts server's bundle).
    let other_td_auth = bootstrap_authority("evil.internal", now);
    let (_, _, wrong_td_resolver) = issue_resolver(
        &other_td_auth,
        "evil.internal",
        &SvidRole::log(REGION, SHARD_0, "node-2"),
        now,
        3600,
    );
    // Case D: Untrusted CA (same trust domain string, distinct root keypair).
    let untrusted_auth = bootstrap_authority(TRUST_DOMAIN, now);
    let (_, _, untrusted_resolver) = issue_resolver(
        &untrusted_auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-2"),
        now,
        3600,
    );

    let bad_resolvers = [
        ("disallowed_worker_role", worker_resolver),
        ("wrong_region", wrong_region_resolver),
        ("wrong_trust_domain", wrong_td_resolver),
        ("untrusted_ca", untrusted_resolver),
    ];

    let expected_rejections = bad_resolvers.len();
    let server_handle = thread::spawn(move || -> Vec<Result<(), String>> {
        let mut results = Vec::with_capacity(expected_rejections);
        for _ in 0..expected_rejections {
            match listener.accept() {
                Ok((_, peer, _)) => {
                    results.push(Err(format!(
                        "unexpectedly accepted peer {}",
                        peer.spiffe_uri
                    )));
                }
                Err(_) => results.push(Ok(())),
            }
        }
        results
    });

    for (label, resolver) in bad_resolvers {
        let connector = LogMtlsConnector::new(
            TRUST_DOMAIN,
            REGION,
            Some(SHARD_0.to_owned()),
            resolver,
            bundle.clone(),
        )
        .expect("build connector");
        // Client either fails during TLS handshake or gets EOF when trying to read after server alert.
        if let Ok((mut stream, _)) = connector.connect(addr) {
            let mut buf = [0u8; 4];
            let io_res = stream.read_exact(&mut buf);
            assert!(
                io_res.is_err(),
                "{label}: rejected peer must not exchange application bytes"
            );
        }
    }

    let results = server_handle.join().expect("server thread panicked");
    for (idx, res) in results.into_iter().enumerate() {
        assert!(res.is_ok(), "case {idx} failed: {res:?}");
    }
}

// ============================================================================
// 4. Client Connector Rejects Non-Log Server SVID and Wrong-Shard Log Server
// ============================================================================

#[test]
fn client_connector_rejects_non_log_server_svid() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();

    // Server mistakenly presents a Scheduler SVID instead of a Log SVID.
    let (_, _, sched_server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::scheduler(REGION, "sched-impostor"),
        now,
        3600,
    );
    let server_cfg = build_mtls_server_config(
        sched_server_resolver,
        bundle.clone(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Api]),
    )
    .expect("build raw server config");
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let raw_listener = TcpListener::bind("127.0.0.1:0").expect("bind raw listener");
    let addr = raw_listener.local_addr().unwrap();

    let server_handle = thread::spawn(move || {
        let (tcp, _) = raw_listener.accept().expect("tcp accept");
        let _ = acceptor.accept(tcp);
    });

    let (_, _, api_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::api(REGION, "api-1"),
        now,
        3600,
    );
    let connector = LogMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Some(SHARD_0.to_owned()),
        api_resolver,
        bundle,
    )
    .expect("build connector");

    let err = connector
        .connect(addr)
        .expect_err("connector must reject non-Log server SVID");
    assert!(
        matches!(err, LogMtlsError::Transport(_)),
        "expected Transport handshake rejection for non-Log server, got {err:?}"
    );

    server_handle.join().expect("server thread panicked");
}

#[test]
fn client_connector_rejects_wrong_shard_log_server_svid() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();

    // Server legitimately has a Log SVID, but for shard-1 instead of shard-0.
    let (_, _, shard1_server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_1, "node-1"),
        now,
        3600,
    );
    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, REGION, shard1_server_resolver, bundle.clone())
        .with_expected_shard(SHARD_1)
        .with_allowed_roles(LogPeerRole::all());
    let listener = LogMtlsListener::bind("127.0.0.1:0", cfg).expect("bind shard-1 listener");
    let addr = listener.local_addr().unwrap();

    let server_handle = thread::spawn(move || {
        let _ = listener.accept();
    });

    let (_, _, api_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::api(REGION, "api-1"),
        now,
        3600,
    );
    let connector = LogMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Some(SHARD_0.to_owned()),
        api_resolver,
        bundle,
    )
    .expect("build shard-0 connector");

    let err = connector
        .connect(addr)
        .expect_err("connector targeting shard-0 must reject shard-1 Log server");
    match err {
        LogMtlsError::ShardMismatch { expected, actual } => {
            assert_eq!(expected, SHARD_0);
            assert_eq!(actual, SHARD_1);
        }
        other => panic!("expected ShardMismatch, got {other:?}"),
    }

    server_handle.join().expect("server thread panicked");
}

// ============================================================================
// 5. Zero-Downtime Hot Leaf Rotation (Worker + Direct) While Stream Stays Open
// ============================================================================

#[test]
fn hot_leaf_rotation_via_worker_and_direct_keeps_open_stream_alive() {
    let base = now_unix_secs();
    let auth = Arc::new(bootstrap_authority(TRUST_DOMAIN, base));
    let bundle = auth.trust_bundle_store();

    let (server_id, server_leaf, server_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        base,
        3600,
    );
    let (client_id, client_leaf, client_resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-2"),
        base,
        3600,
    );

    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, REGION, server_resolver, bundle.clone())
        .with_expected_shard(SHARD_0)
        .with_allowed_roles(LogPeerRole::raft_peers_only())
        .with_rotation_schedule(LeafRotationSchedule::new(0.5));
    let listener = Arc::new(LogMtlsListener::bind("127.0.0.1:0", cfg).expect("bind listener"));
    let addr = listener.local_addr().unwrap();

    let connector = LogMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Some(SHARD_0.to_owned()),
        client_resolver,
        bundle,
    )
    .expect("build connector")
    .with_rotation_schedule(LeafRotationSchedule::new(0.5));

    // Start background SvidRotationWorker on the listener with a deterministic clock.
    let clock_secs = Arc::new(AtomicI64::new(base));
    let worker_clock = Arc::clone(&clock_secs);
    let worker_auth = Arc::clone(&auth);
    let worker_server_id = server_id.clone();
    let server_worker = listener
        .spawn_rotation_worker_with_clock(
            server_leaf,
            Duration::from_millis(10),
            move || worker_clock.load(Ordering::Acquire),
            move |_now| worker_auth.issue_leaf(&worker_server_id, base - 30, 3600),
        )
        .expect("spawn server rotation worker");

    // Start background SvidRotationWorker on the connector as well.
    let client_clock_secs = Arc::new(AtomicI64::new(base));
    let client_worker_clock = Arc::clone(&client_clock_secs);
    let client_worker_auth = Arc::clone(&auth);
    let worker_client_id = client_id.clone();
    let client_worker = connector
        .spawn_rotation_worker_with_clock(
            client_leaf,
            Duration::from_millis(10),
            move || client_worker_clock.load(Ordering::Acquire),
            move |_now| client_worker_auth.issue_leaf(&worker_client_id, base - 30, 3600),
        )
        .expect("spawn client rotation worker");

    // Server thread handles:
    //   1) A long-lived stream that stays open across all rotations (2 frames).
    //   2) A fresh post-rotation connection (1 frame).
    let listener_bg = Arc::clone(&listener);
    let server_handle = thread::spawn(move || {
        let (mut long_lived, peer1, _) = listener_bg.accept().expect("accept long-lived");
        assert_eq!(peer1.role, LogPeerRole::Log);
        assert_eq!(peer1.peer_id, "node-2");
        assert_eq!(peer1.shard.as_deref(), Some(SHARD_0));

        // Frame 1 before rotation
        let f1 = read_frame(&mut long_lived).expect("read pre-rotation frame");
        assert_eq!(f1, b"before-rotation");
        write_frame(&mut long_lived, b"ack-before").expect("write pre-rotation ack");

        // Accept a brand-new connection after both sides rotated their leaves
        let (mut post_rot, peer2, _) = listener_bg.accept().expect("accept post-rotation");
        assert_eq!(peer2.spiffe_id, peer1.spiffe_id);
        let f_new = read_frame(&mut post_rot).expect("read post-rotation frame");
        assert_eq!(f_new, b"post-rotation-conn");
        write_frame(&mut post_rot, b"ack-post-conn").expect("write post-rotation ack");

        // Frame 2 on the original pre-rotation stream still works seamlessly
        let f2 = read_frame(&mut long_lived).expect("read second frame on long-lived stream");
        assert_eq!(f2, b"after-rotation");
        write_frame(&mut long_lived, b"ack-after").expect("write post-rotation ack on long-lived");
    });

    // Open the long-lived stream BEFORE any rotation.
    let (mut live_client, live_server_peer) = connector.connect(addr).expect("connect long-lived");
    assert_eq!(live_server_peer.spiffe_id, server_id);
    write_frame(&mut live_client, b"before-rotation").expect("write pre-rotation");
    assert_eq!(
        read_frame(&mut live_client).expect("read pre-rotation ack"),
        b"ack-before"
    );

    // Advance deterministic clocks past 50% TTL (base - 60 + 1800 = base + 1740 -> use base + 2000).
    assert_eq!(listener.leaf_rotations(), 0);
    assert_eq!(connector.leaf_rotations(), 0);
    clock_secs.store(base + 2000, Ordering::Release);
    client_clock_secs.store(base + 2000, Ordering::Release);

    let deadline = Instant::now() + Duration::from_secs(3);
    while (listener.leaf_rotations() < 1 || connector.leaf_rotations() < 1)
        && Instant::now() < deadline
    {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        listener.leaf_rotations() >= 1,
        "listener worker must have rotated leaf"
    );
    assert!(
        connector.leaf_rotations() >= 1,
        "connector worker must have rotated leaf"
    );

    // Both workers have exercised rotation on the open stream. Join them before
    // measuring the exact counter increment from each direct rotation.
    server_worker.stop();
    client_worker.stop();

    // Also exercise direct hot rotation on both listener and connector.
    let direct_server_leaf = auth.issue_leaf(&server_id, base - 10, 3600).unwrap();
    let before_srv = listener.leaf_rotations();
    listener
        .rotate_leaf(&direct_server_leaf)
        .expect("direct listener rotate_leaf");
    assert_eq!(listener.leaf_rotations(), before_srv + 1);

    let direct_client_leaf = auth.issue_leaf(&client_id, base - 10, 3600).unwrap();
    let before_cli = connector.leaf_rotations();
    connector
        .rotate_leaf(&direct_client_leaf)
        .expect("direct connector rotate_leaf");
    assert_eq!(connector.leaf_rotations(), before_cli + 1);

    // Open a new connection using the newly rotated leaves.
    let (mut post_client, post_peer) = connector
        .connect(addr)
        .expect("post-rotation connect must succeed");
    assert_eq!(post_peer.spiffe_id, server_id);
    write_frame(&mut post_client, b"post-rotation-conn").expect("write post-rotation");
    assert_eq!(
        read_frame(&mut post_client).expect("read post-rotation ack"),
        b"ack-post-conn"
    );
    drop(post_client);

    // Continue exchanging bytes on the pre-rotation stream.
    write_frame(&mut live_client, b"after-rotation").expect("write after-rotation");
    assert_eq!(
        read_frame(&mut live_client).expect("read after-rotation ack"),
        b"ack-after"
    );
    drop(live_client);

    server_handle.join().expect("server thread panicked");
}

// ============================================================================
// 6. Config Validation & Direct `verify_log_peer` Edge Cases
// ============================================================================

#[test]
fn empty_allowed_roles_and_verify_log_peer_errors() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();
    let (_, _, resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        now,
        3600,
    );

    let empty_cfg =
        LogMtlsConfig::new(TRUST_DOMAIN, REGION, resolver, bundle).with_allowed_roles(Vec::new());
    let err =
        LogMtlsListener::bind("127.0.0.1:0", empty_cfg).expect_err("empty allowed_roles must fail");
    assert!(matches!(err, LogMtlsError::EmptyAllowedRoles));

    // Role conversion round-trips
    for role in LogPeerRole::all() {
        let kind = role.to_svid_role_kind();
        assert_eq!(LogPeerRole::from_svid_role_kind(kind), Some(role));
    }
    assert_eq!(LogPeerRole::from_svid_role_kind(SvidRoleKind::Switch), None);
    assert_eq!(LogPeerRole::from_svid_role_kind(SvidRoleKind::Edge), None);
    assert_eq!(LogPeerRole::control_plane().len(), 5);
    assert_eq!(LogPeerRole::raft_peers_only(), vec![LogPeerRole::Log]);

    // Direct verify_log_peer error variants
    let log_svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, SHARD_0, "n1")).unwrap();
    assert!(matches!(
        verify_log_peer(&log_svid, TRUST_DOMAIN, REGION, Some(SHARD_0), &[]),
        Err(LogMtlsError::EmptyAllowedRoles)
    ));
    assert!(matches!(
        verify_log_peer(
            &log_svid,
            "other.internal",
            REGION,
            Some(SHARD_0),
            &LogPeerRole::all()
        ),
        Err(LogMtlsError::TrustDomainMismatch { .. })
    ));
    assert!(matches!(
        verify_log_peer(
            &log_svid,
            TRUST_DOMAIN,
            "eu-central",
            Some(SHARD_0),
            &LogPeerRole::all()
        ),
        Err(LogMtlsError::RegionMismatch { .. })
    ));
    assert!(matches!(
        verify_log_peer(
            &log_svid,
            TRUST_DOMAIN,
            REGION,
            Some(SHARD_1),
            &LogPeerRole::all()
        ),
        Err(LogMtlsError::ShardMismatch { .. })
    ));

    let worker_svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "w1")).unwrap();
    assert!(matches!(
        verify_log_peer(
            &worker_svid,
            TRUST_DOMAIN,
            REGION,
            Some(SHARD_0),
            &LogPeerRole::control_plane()
        ),
        Err(LogMtlsError::UnauthorizedRole {
            role: LogPeerRole::Worker,
            ..
        })
    ));

    let switch_svid = SvidId::from_role(TRUST_DOMAIN, &SvidRole::switch(REGION, "sw1")).unwrap();
    assert!(matches!(
        verify_log_peer(
            &switch_svid,
            TRUST_DOMAIN,
            REGION,
            None,
            &LogPeerRole::all()
        ),
        Err(LogMtlsError::InvalidPeerRole { .. })
    ));
}

#[test]
fn empty_region_is_rejected_fail_closed() {
    let now = now_unix_secs();
    let auth = bootstrap_authority(TRUST_DOMAIN, now);
    let bundle = auth.trust_bundle_store();
    let (_, _, resolver) = issue_resolver(
        &auth,
        TRUST_DOMAIN,
        &SvidRole::log(REGION, SHARD_0, "node-1"),
        now,
        3600,
    );

    let cfg = LogMtlsConfig::new(TRUST_DOMAIN, "", Arc::clone(&resolver), bundle.clone());
    assert!(matches!(cfg.peer_policy(), Err(LogMtlsError::Svid(_))));
    assert!(matches!(
        LogMtlsListener::bind("127.0.0.1:0", cfg),
        Err(LogMtlsError::Svid(_))
    ));
    assert!(matches!(
        LogMtlsConnector::new(TRUST_DOMAIN, "", Some(SHARD_0.to_owned()), resolver, bundle),
        Err(LogMtlsError::Svid(_))
    ));
}
