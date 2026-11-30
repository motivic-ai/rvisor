#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ring::signature::Ed25519KeyPair;
use rvisor_infra_svid::{
    AttestationError, AttestorRegistry, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    Ed25519KeyMaterial, GcpIdTokenAttestor, GcpIdTokenConfig, GcpJwtAlgorithm, GcpTrustKey,
    LeafRotationSchedule, MtlsTcpAcceptor, MtlsTcpConnector, MtlsTransportError, NodeAttestor,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, SvidRotationGuard,
    SvidRotationWorker, TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config,
    now_unix_secs, sign_gcp_jwt_eddsa,
};

// ============================================================================
// 1. Real Loopback TCP MtlsTcpAcceptor + MtlsTcpConnector Full-Duplex Echo
// ============================================================================

#[test]
fn mtls_transport_loopback_full_duplex_echo_and_peer_svids() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle_store = auth.trust_bundle_store();

    let server_id = SvidId::from_role(
        "rvisor.internal",
        &SvidRole::scheduler("us-west", "sched-1"),
    )
    .unwrap();
    let client_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-42")).unwrap();

    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let client_leaf = auth.issue_leaf(&client_id, now - 60, 3600).unwrap();

    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());
    let client_resolver = Arc::new(RotatingSvidStore::new(&client_leaf).unwrap());

    let server_cfg = build_mtls_server_config(
        server_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let client_cfg = build_mtls_client_config(
        client_resolver,
        bundle_store,
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Scheduler]),
    )
    .unwrap();

    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let connector = MtlsTcpConnector::new(client_cfg)
        .with_connect_timeout(Duration::from_secs(5))
        .with_handshake_timeout(Duration::from_secs(5));

    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || -> Result<SvidId, String> {
        let (tcp, _) = listener.accept().map_err(|e| format!("tcp accept: {e}"))?;
        let mut tls = acceptor
            .accept(tcp)
            .map_err(|e| format!("mtls accept: {e}"))?;
        let peer = tls.peer_svid().clone();

        // Echo two rounds of payloads to verify full-duplex stream I/O
        let mut buf = [0u8; 16];
        for _ in 0..2 {
            tls.read_exact(&mut buf)
                .map_err(|e| format!("server read: {e}"))?;
            tls.write_all(&buf)
                .map_err(|e| format!("server write: {e}"))?;
            tls.flush().map_err(|e| format!("server flush: {e}"))?;
        }
        Ok(peer)
    });

    let mut client = connector
        .connect(addr, "rvisor.internal")
        .expect("mtls connect");
    assert_eq!(client.peer_svid(), &server_id);
    assert_eq!(client.get_ref().peer_addr().unwrap(), addr);

    for msg in [b"hello-rvisor-001", b"full-duplex-0002"] {
        client.write_all(msg).expect("client write");
        client.flush().expect("client flush");
        let mut echo = [0u8; 16];
        client.read_exact(&mut echo).expect("client read");
        assert_eq!(&echo, msg);
    }

    let (_conn, _tcp) = client.into_inner();
    let observed_client = server_thread
        .join()
        .expect("server thread panicked")
        .expect("server echo failed");
    assert_eq!(observed_client, client_id);

    // Invalid SNI fails cleanly
    let err = connector
        .connect(addr, "")
        .expect_err("empty SNI must fail");
    assert!(matches!(err, MtlsTransportError::InvalidServerName(_)));
}

// ============================================================================
// 2. Peer Policy Rejection Over Real TCP
// ============================================================================

fn run_single_transport_exchange(
    acceptor: MtlsTcpAcceptor,
    connector: MtlsTcpConnector,
) -> Result<(SvidId, SvidId), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
    let addr = listener.local_addr().map_err(|e| e.to_string())?;

    let server_thread = thread::spawn(move || -> Result<SvidId, String> {
        let (tcp, _) = listener.accept().map_err(|e| e.to_string())?;
        let mut stream = acceptor.accept(tcp).map_err(|e| e.to_string())?;
        let peer = stream.peer_svid().clone();
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).map_err(|e| e.to_string())?;
        stream.write_all(b"pong").map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        Ok(peer)
    });

    let client_res = (|| -> Result<SvidId, String> {
        let mut stream = connector
            .connect(addr, "rvisor.internal")
            .map_err(|e| e.to_string())?;
        let peer = stream.peer_svid().clone();
        stream.write_all(b"ping").map_err(|e| e.to_string())?;
        stream.flush().map_err(|e| e.to_string())?;
        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).map_err(|e| e.to_string())?;
        Ok(peer)
    })();

    let server_res = server_thread
        .join()
        .map_err(|_| "server panicked".to_owned())?;

    match (server_res, client_res) {
        (Ok(c), Ok(s)) => Ok((c, s)),
        (Err(e), _) | (_, Err(e)) => Err(e),
    }
}

#[test]
fn mtls_transport_rejects_wrong_role_wrong_region_and_untrusted_ca() {
    let now = now_unix_secs();
    let auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle_store = auth.trust_bundle_store();

    let server_id =
        SvidId::from_role("rvisor.internal", &SvidRole::membership("us-west", "m-1")).unwrap();
    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());

    // Server only allows Worker role in us-west
    let server_cfg = build_mtls_server_config(
        server_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));

    // Case A: Wrong role (Edge in us-west)
    let edge_id = SvidId::from_role("rvisor.internal", &SvidRole::edge("us-west", "e-1")).unwrap();
    let edge_leaf = auth.issue_leaf(&edge_id, now - 60, 3600).unwrap();
    let edge_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap()),
        bundle_store.clone(),
        PeerPolicy::any_in_trust_domain("rvisor.internal"),
    )
    .unwrap();
    assert!(
        run_single_transport_exchange(acceptor.clone(), MtlsTcpConnector::new(edge_cfg)).is_err(),
        "wrong role must fail closed"
    );

    // Case B: Wrong region (Worker in eu-central)
    let eu_worker =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("eu-central", "w-9")).unwrap();
    let eu_leaf = auth.issue_leaf(&eu_worker, now - 60, 3600).unwrap();
    let eu_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&eu_leaf).unwrap()),
        bundle_store.clone(),
        PeerPolicy::any_in_trust_domain("rvisor.internal"),
    )
    .unwrap();
    assert!(
        run_single_transport_exchange(acceptor.clone(), MtlsTcpConnector::new(eu_cfg)).is_err(),
        "wrong region must fail closed"
    );

    // Case C: Untrusted CA root
    let rogue_auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let rogue_worker =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-rogue")).unwrap();
    let rogue_leaf = rogue_auth
        .issue_leaf(&rogue_worker, now - 60, 3600)
        .unwrap();
    let rogue_cfg = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&rogue_leaf).unwrap()),
        bundle_store,
        PeerPolicy::any_in_trust_domain("rvisor.internal"),
    )
    .unwrap();
    assert!(
        run_single_transport_exchange(acceptor, MtlsTcpConnector::new(rogue_cfg)).is_err(),
        "untrusted CA must fail closed"
    );
}

// ============================================================================
// 3. Zero-Downtime Loop-2 Leaf Rotation & Loop-1 Root Rotation Over Live Transport
// ============================================================================

#[test]
fn mtls_transport_zero_downtime_leaf_and_root_rotation() {
    let now = now_unix_secs();
    let mut auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let bundle_store = auth.trust_bundle_store();

    let server_id =
        SvidId::from_role("rvisor.internal", &SvidRole::log("us-west", "s0", "n1")).unwrap();
    let client_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w1")).unwrap();

    let mut server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let mut client_leaf = auth.issue_leaf(&client_id, now - 60, 3600).unwrap();

    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());
    let client_resolver = Arc::new(RotatingSvidStore::new(&client_leaf).unwrap());

    let server_cfg = build_mtls_server_config(
        server_resolver.clone(),
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let client_cfg = build_mtls_client_config(
        client_resolver.clone(),
        bundle_store,
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Log]),
    )
    .unwrap();

    // Build acceptor and connector ONCE and reuse across all rotations
    let acceptor = MtlsTcpAcceptor::new(server_cfg).with_handshake_timeout(Duration::from_secs(5));
    let connector =
        MtlsTcpConnector::new(client_cfg).with_handshake_timeout(Duration::from_secs(5));

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Keep an existing connection open across both Loop-2 leaf rotation and Loop-1 root rotation
    let acceptor_bg = acceptor.clone();
    let existing_server = thread::spawn(move || -> Result<(), String> {
        let (tcp, _) = listener.accept().map_err(|e| e.to_string())?;
        let mut tls = acceptor_bg.accept(tcp).map_err(|e| e.to_string())?;
        let mut buf = [0u8; 5];
        tls.read_exact(&mut buf).map_err(|e| e.to_string())?;
        assert_eq!(&buf, b"early");
        tls.write_all(b"ok-01").map_err(|e| e.to_string())?;
        tls.flush().map_err(|e| e.to_string())?;

        // Second message arrives AFTER leaf and root rotations complete
        tls.read_exact(&mut buf).map_err(|e| e.to_string())?;
        assert_eq!(&buf, b"after");
        tls.write_all(b"ok-02").map_err(|e| e.to_string())?;
        tls.flush().map_err(|e| e.to_string())?;
        Ok(())
    });

    let mut live_client = connector.connect(addr, "rvisor.internal").unwrap();
    live_client.write_all(b"early").unwrap();
    live_client.flush().unwrap();
    let mut resp = [0u8; 5];
    live_client.read_exact(&mut resp).unwrap();
    assert_eq!(&resp, b"ok-01");

    // Loop-2 leaf rotation via LeafRotationSchedule
    let schedule = LeafRotationSchedule::default();
    assert!(
        !schedule.should_renew(&server_leaf, now),
        "fresh leaf should not renew immediately"
    );
    // Simulate time past 50% TTL to trigger rotation into RotatingSvidStore
    let rotated = schedule
        .maybe_rotate_leaf(&mut server_leaf, &server_resolver, now + 2000, |_| {
            auth.issue_leaf(&server_id, now - 30, 3600)
        })
        .unwrap();
    assert!(rotated);

    // Loop-1 root rotation: both old root (client) and new root (server) are trusted during overlap
    auth.rotate_root(
        now - 20,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let server_leaf_r2 = auth.issue_leaf(&server_id, now - 20, 3600).unwrap();
    server_resolver.update(&server_leaf_r2).unwrap();

    // New connection with R1 client <-> R2 server succeeds during overlap
    let (obs_c, obs_s) = run_single_transport_exchange(acceptor.clone(), connector.clone())
        .expect("overlap handshake must succeed");
    assert_eq!(obs_c, client_id);
    assert_eq!(obs_s, server_id);

    // Rotate client leaf to R2 and retire R1
    client_leaf = auth.issue_leaf(&client_id, now - 10, 3600).unwrap();
    client_resolver.update(&client_leaf).unwrap();
    auth.retire_previous_root();

    // New connection with R2 client <-> R2 server succeeds after R1 retirement
    let (obs_c, obs_s) = run_single_transport_exchange(acceptor, connector)
        .expect("post-retirement R2 handshake must succeed");
    assert_eq!(obs_c, client_id);
    assert_eq!(obs_s, server_id);

    // Pre-existing connection established before rotations still functions cleanly!
    live_client.write_all(b"after").unwrap();
    live_client.flush().unwrap();
    live_client.read_exact(&mut resp).unwrap();
    assert_eq!(&resp, b"ok-02");
    drop(live_client);

    existing_server
        .join()
        .expect("existing server thread panicked")
        .expect("existing connection failed after rotation");
}

// ============================================================================
// 4. SvidRotationWorker Automatic Renewal & Clean Drop Shutdown
// ============================================================================

#[test]
fn svid_rotation_worker_renews_automatically_and_stops_cleanly_on_drop() {
    let base = now_unix_secs();
    let auth = Arc::new(
        TwoLoopAuthority::new(
            "rvisor.internal",
            base - 60,
            DEFAULT_ROOT_TTL_SECS,
            DEFAULT_INTERMEDIATE_TTL_SECS,
        )
        .unwrap(),
    );
    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-rot")).unwrap();
    let initial_leaf = auth.issue_leaf(&worker_id, base - 60, 120).unwrap();
    let initial_serial = initial_leaf.cert_chain_der[0].as_ref().to_vec();

    let store = Arc::new(RotatingSvidStore::new(&initial_leaf).unwrap());
    let current_leaf = Arc::new(Mutex::new(initial_leaf));
    let simulated_now = Arc::new(AtomicI64::new(base - 30));
    let rotations = Arc::new(AtomicUsize::new(0));

    let schedule = LeafRotationSchedule::new(0.5);
    let worker_auth = Arc::clone(&auth);
    let worker_store = Arc::clone(&store);
    let worker_leaf = Arc::clone(&current_leaf);
    let worker_now = Arc::clone(&simulated_now);
    let worker_rotations = Arc::clone(&rotations);
    let worker_svid = worker_id.clone();

    let guard: SvidRotationGuard =
        SvidRotationWorker::spawn(Duration::from_millis(10), move || {
            let now = worker_now.load(Ordering::SeqCst);
            let mut leaf_guard = worker_leaf.lock().unwrap();
            if let Ok(true) = schedule.maybe_rotate_leaf(&mut leaf_guard, &worker_store, now, |t| {
                worker_auth.issue_leaf(&worker_svid, t, 120)
            }) {
                worker_rotations.fetch_add(1, Ordering::SeqCst);
            }
        })
        .expect("spawn rotation worker");

    // Advance simulated clock past 50% TTL (base - 60 + 60 = base)
    simulated_now.store(base + 10, Ordering::SeqCst);

    let deadline = Instant::now() + Duration::from_secs(2);
    while rotations.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        rotations.load(Ordering::SeqCst) >= 1,
        "rotation worker should have renewed leaf"
    );
    assert_ne!(
        current_leaf.lock().unwrap().cert_chain_der[0].as_ref(),
        initial_serial.as_slice(),
        "leaf certificate DER must have changed after rotation"
    );

    // Dropping the guard wakes the worker immediately and joins cleanly (even with a long interval)
    drop(guard);

    let long_interval_worker =
        SvidRotationWorker::spawn(Duration::from_secs(3600), || {}).expect("spawn long worker");
    let drop_start = Instant::now();
    drop(long_interval_worker);
    assert!(
        drop_start.elapsed() < Duration::from_secs(1),
        "Drop must wake condvar immediately rather than waiting for full interval"
    );
}

// ============================================================================
// 5. GcpIdTokenAttestor Tests
// ============================================================================

struct GcpPayloadSpec<'a> {
    iss: &'a str,
    aud: &'a str,
    iat: i64,
    exp: i64,
    nbf: Option<i64>,
    jti: Option<&'a str>,
    project_id: &'a str,
    zone: &'a str,
    instance_id_json: &'a str,
}

impl<'a> GcpPayloadSpec<'a> {
    fn to_json(&self) -> String {
        let nbf_part = self
            .nbf
            .map(|v| format!(r#","nbf":{v}"#))
            .unwrap_or_default();
        let jti_part = self
            .jti
            .map(|v| format!(r#","jti":"{v}""#))
            .unwrap_or_default();
        format!(
            r#"{{"iss":"{}","aud":"{}","iat":{},"exp":{}{nbf_part}{jti_part},"google":{{"compute_engine":{{"project_id":"{}","zone":"{}","instance_id":{}}}}}}}"#,
            self.iss,
            self.aud,
            self.iat,
            self.exp,
            self.project_id,
            self.zone,
            self.instance_id_json
        )
    }
}

#[test]
fn gcp_id_token_attestor_eddsa_happy_path_numeric_instance_and_zone_mapping() {
    let now = 1_750_000_000i64;
    let key_mat = Ed25519KeyMaterial::generate().unwrap();
    let key_pair = Ed25519KeyPair::from_pkcs8(key_mat.pkcs8_der()).unwrap();

    let mut zone_map = HashMap::new();
    zone_map.insert("us-central1-a".to_owned(), "us-central".to_owned());

    let attestor = GcpIdTokenAttestor::new(GcpIdTokenConfig {
        trust_domain: "rvisor.internal".into(),
        expected_audience: "https://control.rvisor.internal".into(),
        allowed_projects: vec!["rvisor-prod-123".into()],
        zone_to_region: zone_map,
        allowed_regions: vec!["us-central".into(), "us-west1".into()],
        trust_keys: vec![GcpTrustKey::eddsa("gcp-k1", *key_mat.public_key())],
        ..Default::default()
    })
    .expect("valid GCP config")
    .with_clock(move || now);

    assert_eq!(attestor.provider(), "gcp");

    // 1. Mapped zone ("us-central1-a" -> "us-central") + string instance_id
    let payload_mapped = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 10,
        exp: now + 300,
        nbf: Some(now - 10),
        jti: Some("jti-001"),
        project_id: "rvisor-prod-123",
        zone: "us-central1-a",
        instance_id_json: r#""1234567890123456789""#,
    }
    .to_json();
    let jwt_mapped = sign_gcp_jwt_eddsa("gcp-k1", &payload_mapped, &key_pair);
    let svid = attestor
        .attest(jwt_mapped.as_bytes())
        .expect("valid GCP JWT");
    assert_eq!(
        svid.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-central/worker/1234567890123456789"
    );

    // 2. Replay of exact same token / jti rejected
    assert!(
        matches!(
            attestor.attest(jwt_mapped.as_bytes()),
            Err(AttestationError::InvalidEvidence(_))
        ),
        "replayed GCP JWT must be rejected"
    );

    // 3. Unmapped zone ("us-west1-b" -> derived "us-west1") + numeric instance_id
    let payload_derived = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 5,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "rvisor-prod-123",
        zone: "us-west1-b",
        instance_id_json: "9876543210",
    }
    .to_json();
    let jwt_derived = sign_gcp_jwt_eddsa("gcp-k1", &payload_derived, &key_pair);
    let svid2 = attestor
        .attest(jwt_derived.as_bytes())
        .expect("valid derived-zone numeric-id JWT");
    assert_eq!(
        svid2.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-west1/worker/9876543210"
    );

    // 4. Works through AttestorRegistry under provider "gcp"
    let mut registry = AttestorRegistry::new();
    registry.register(Arc::new(attestor));
    let payload_reg = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 1,
        exp: now + 300,
        nbf: None,
        jti: Some("jti-reg"),
        project_id: "rvisor-prod-123",
        zone: "us-west1-c",
        instance_id_json: r#""424242""#,
    }
    .to_json();
    let jwt_reg = sign_gcp_jwt_eddsa("gcp-k1", &payload_reg, &key_pair);
    let svid_reg = registry
        .attest("gcp", jwt_reg.as_bytes())
        .expect("registry gcp dispatch");
    assert_eq!(
        svid_reg.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-west1/worker/424242"
    );
}

#[test]
fn gcp_id_token_attestor_rejections_and_rs256_negative_cases() {
    let now = 1_750_000_000i64;
    let key_mat = Ed25519KeyMaterial::generate().unwrap();
    let key_pair = Ed25519KeyPair::from_pkcs8(key_mat.pkcs8_der()).unwrap();

    // Fail closed when allowed_projects is empty
    let empty_projects_res = GcpIdTokenAttestor::new(GcpIdTokenConfig {
        trust_domain: "rvisor.internal".into(),
        expected_audience: "https://control.rvisor.internal".into(),
        allowed_projects: vec![],
        trust_keys: vec![GcpTrustKey::eddsa("gcp-k1", *key_mat.public_key())],
        ..Default::default()
    });
    assert!(matches!(
        empty_projects_res,
        Err(AttestationError::Unconfigured)
    ));

    let attestor = GcpIdTokenAttestor::new(GcpIdTokenConfig {
        trust_domain: "rvisor.internal".into(),
        expected_audience: "https://control.rvisor.internal".into(),
        allowed_projects: vec!["allowed-proj".into()],
        allowed_regions: vec!["us-central1".into()],
        max_clock_skew_secs: 60,
        trust_keys: vec![
            GcpTrustKey::eddsa("gcp-ed1", *key_mat.public_key()),
            GcpTrustKey::rs256("gcp-rs1", vec![0x30, 0x05, 0x02, 0x01, 0x01, 0x02, 0x00]),
        ],
        ..Default::default()
    })
    .unwrap()
    .with_clock(move || now);

    // 1. Invalid signature (tampered payload)
    let valid_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 10,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1001""#,
    }
    .to_json();
    let valid_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &valid_payload, &key_pair);
    // Tamper a non-final base64url char: an Ed25519 64-byte signature encodes to 86
    // base64url chars with 4 unused trailing bits in the final char, so flipping the
    // final char can trigger canonical base64url decoding rejection instead of
    // cryptographic signature rejection.
    let mut tampered = valid_jwt.into_bytes();
    let idx = tampered.len() - 2;
    tampered[idx] = if tampered[idx] == b'A' { b'B' } else { b'A' };
    assert!(attestor.attest(&tampered).is_err());

    // 2. Expired `exp` beyond skew
    let expired_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 600,
        exp: now - 61,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1002""#,
    }
    .to_json();
    let expired_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &expired_payload, &key_pair);
    assert!(attestor.attest(expired_jwt.as_bytes()).is_err());

    // 3. Future `iat` beyond skew
    let future_iat_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now + 61,
        exp: now + 600,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1003""#,
    }
    .to_json();
    let future_iat_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &future_iat_payload, &key_pair);
    assert!(attestor.attest(future_iat_jwt.as_bytes()).is_err());

    // 4. Wrong `aud`
    let wrong_aud_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://wrong.example.com",
        iat: now - 10,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1004""#,
    }
    .to_json();
    let wrong_aud_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &wrong_aud_payload, &key_pair);
    assert!(attestor.attest(wrong_aud_jwt.as_bytes()).is_err());

    // 5. Wrong `iss`
    let wrong_iss_payload = GcpPayloadSpec {
        iss: "https://evil.example.com",
        aud: "https://control.rvisor.internal",
        iat: now - 10,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1005""#,
    }
    .to_json();
    let wrong_iss_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &wrong_iss_payload, &key_pair);
    assert!(attestor.attest(wrong_iss_jwt.as_bytes()).is_err());

    // 6. Disallowed `project_id`
    let bad_proj_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 10,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "other-proj",
        zone: "us-central1-a",
        instance_id_json: r#""1006""#,
    }
    .to_json();
    let bad_proj_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &bad_proj_payload, &key_pair);
    assert!(attestor.attest(bad_proj_jwt.as_bytes()).is_err());

    // 7. Disallowed derived region
    let bad_region_payload = GcpPayloadSpec {
        iss: "https://accounts.google.com",
        aud: "https://control.rvisor.internal",
        iat: now - 10,
        exp: now + 300,
        nbf: None,
        jti: None,
        project_id: "allowed-proj",
        zone: "europe-west4-a",
        instance_id_json: r#""1007""#,
    }
    .to_json();
    let bad_region_jwt = sign_gcp_jwt_eddsa("gcp-ed1", &bad_region_payload, &key_pair);
    assert!(attestor.attest(bad_region_jwt.as_bytes()).is_err());

    // 8. Unknown `kid`
    let unknown_kid_jwt = sign_gcp_jwt_eddsa("gcp-unknown", &valid_payload, &key_pair);
    assert!(attestor.attest(unknown_kid_jwt.as_bytes()).is_err());

    // 9. Algorithm confusion: RS256 kid presented with EdDSA header must fail
    let alg_mismatch_jwt = sign_gcp_jwt_eddsa("gcp-rs1", &valid_payload, &key_pair);
    assert!(attestor.attest(alg_mismatch_jwt.as_bytes()).is_err());

    // 10. RS256 format with invalid signature fails verification
    // Header: {"alg":"RS256","kid":"gcp-rs1","typ":"JWT"} -> base64url
    let rs256_jwt = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImdjcC1yczEiLCJ0eXAiOiJKV1QifQ.e30.AAAA";
    assert!(attestor.attest(rs256_jwt.as_bytes()).is_err());
    assert_eq!(GcpJwtAlgorithm::Rs256.as_jwt_alg(), "RS256");
    assert_eq!(GcpJwtAlgorithm::EdDsa.as_jwt_alg(), "EdDSA");

    // 11. Extra dot segments / oversized tokens rejected
    assert!(attestor.attest(b"a.b.c.d").is_err());
    let oversized = vec![b'a'; 17 * 1024];
    assert!(attestor.attest(&oversized).is_err());
}
