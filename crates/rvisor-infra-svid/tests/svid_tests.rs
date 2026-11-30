#![forbid(unsafe_code)]

use std::collections::HashSet;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::thread;

use ring::signature::Ed25519KeyPair;
use rustls::{ClientConnection, ServerConnection, StreamOwned};
use rustls_pki_types::ServerName;
use rvisor_infra_svid::{
    AllowedPeers, AttachTicketClaims, AttachTicketIssuer, AttachTicketKeyPair, AttachTicketKind,
    AttachTicketVerifier, AttachTicketVerifyOptions, AttestationError, AttestorRegistry,
    AwsIidAttestor, AwsIidConfig, AwsIidEvidence, AwsIidTrustKey, BareMetalEvidence,
    BareMetalKeyAttestor, DEFAULT_ATTACH_TICKET_TTL_MS, DEFAULT_INTERMEDIATE_TTL_SECS,
    DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, Ed25519KeyMaterial, MAX_ATTACH_TICKET_LEN,
    NodeAttestor, ParsedCert, PeerPolicy, RotatingSvidStore, StaticTokenAttestor,
    SvidClientCertVerifier, SvidId, SvidRole, SvidRoleKind, SvidServerCertVerifier, TicketError,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_client_config_with_verifier,
    build_mtls_server_config, build_mtls_server_config_with_verifier, now_unix_secs,
    peer_svid_from_client_conn, peer_svid_from_server_conn,
};
use rvisor_protocol::{JobId, PlacementEpoch};

// ============================================================================
// 1. Canonical SPIFFE Identities, Roles, and PeerPolicy
// ============================================================================

#[test]
fn canonical_roles_roundtrip_and_spiffe_uri_parsing() {
    let cases = [
        (
            SvidRole::worker("us-west-2", "w-01"),
            "spiffe://rvisor.internal/region/us-west-2/worker/w-01",
            SvidRoleKind::Worker,
        ),
        (
            SvidRole::switch("us-west-2", "sw-01"),
            "spiffe://rvisor.internal/region/us-west-2/switch/sw-01",
            SvidRoleKind::Switch,
        ),
        (
            SvidRole::edge("eu-central-1", "edge-07"),
            "spiffe://rvisor.internal/region/eu-central-1/edge/edge-07",
            SvidRoleKind::Edge,
        ),
        (
            SvidRole::api("us-east-1", "api-3"),
            "spiffe://rvisor.internal/region/us-east-1/api/api-3",
            SvidRoleKind::Api,
        ),
        (
            SvidRole::scheduler("us-east-1", "sched-0"),
            "spiffe://rvisor.internal/region/us-east-1/scheduler/sched-0",
            SvidRoleKind::Scheduler,
        ),
        (
            SvidRole::log("us-west-2", "shard-4", "node-2"),
            "spiffe://rvisor.internal/region/us-west-2/log/shard-4/node-2",
            SvidRoleKind::Log,
        ),
        (
            SvidRole::membership("us-west-2", "m-0"),
            "spiffe://rvisor.internal/region/us-west-2/membership/m-0",
            SvidRoleKind::Membership,
        ),
        (
            SvidRole::autoscaler("ap-south-1", "as-1"),
            "spiffe://rvisor.internal/region/ap-south-1/autoscaler/as-1",
            SvidRoleKind::Autoscaler,
        ),
    ];

    for (role, expected_uri, expected_kind) in cases {
        assert_eq!(role.kind(), expected_kind);
        let id = SvidId::from_role("rvisor.internal", &role).expect("valid role");
        assert_eq!(id.to_spiffe_uri(), expected_uri);
        let parsed = SvidId::parse_spiffe_uri(expected_uri).expect("parse uri");
        assert_eq!(parsed, id);
        assert_eq!(parsed.role().expect("parse role"), role);
    }

    // Legacy leading-slash formatting preserved
    let legacy = SvidId::new("rvisor.internal", "/region/us-west/worker/w1");
    assert_eq!(
        legacy.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-west/worker/w1"
    );
    assert_eq!(
        legacy.role().expect("role from leading slash"),
        SvidRole::worker("us-west", "w1")
    );

    // Invalid URIs rejected
    for bad in [
        "https://rvisor.internal/region/us-west/worker/w1",
        "spiffe://rvisor.internal",
        "spiffe://rvisor.internal/",
        "spiffe://UPPER.CASE/region/us-west/worker/w1",
        "spiffe://rvisor.internal/region/../worker/w1",
        "spiffe://rvisor.internal/region//worker/w1",
        "spiffe://rvisor.internal/region/us-west/worker/w1?foo=bar",
        "spiffe://rvisor.internal/region/us-west/worker/w1#frag",
        "spiffe://rvisor.internal/region/us-west/worker/w1/",
    ] {
        assert!(
            SvidId::parse_spiffe_uri(bad).is_err(),
            "expected error for {bad}"
        );
    }
}

#[test]
fn peer_policy_matching() {
    let worker_west =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w1")).unwrap();
    let worker_east =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-east", "w2")).unwrap();
    let edge_west = SvidId::from_role("rvisor.internal", &SvidRole::edge("us-west", "e1")).unwrap();
    let other_td = SvidId::from_role("other.internal", &SvidRole::worker("us-west", "w1")).unwrap();

    let any_td = PeerPolicy::any_in_trust_domain("rvisor.internal");
    assert!(any_td.allows(&worker_west));
    assert!(any_td.allows(&edge_west));
    assert!(!any_td.allows(&other_td));

    let roles_td = AllowedPeers::roles_in_trust_domain(
        "rvisor.internal",
        [SvidRoleKind::Worker, SvidRoleKind::Switch],
    );
    assert!(roles_td.allows(&worker_west));
    assert!(roles_td.allows(&worker_east));
    assert!(!roles_td.allows(&edge_west));
    assert!(!roles_td.allows(&other_td));

    let roles_region =
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]);
    assert!(roles_region.allows(&worker_west));
    assert!(!roles_region.allows(&worker_east));
    assert!(!roles_region.allows(&edge_west));

    let exact = PeerPolicy::exact(worker_west.clone());
    assert!(exact.allows(&worker_west));
    assert!(!exact.allows(&worker_east));
}

// ============================================================================
// 2. X.509 v3 Ed25519 DER Roundtrip & Trust Bundle Verification
// ============================================================================

#[test]
fn x509_generalized_time_and_tamper_detection() {
    // Year 2055 forces GeneralizedTime encoding (>= 2050)
    let ts_2055: i64 = 2_682_374_400; // 2055-01-01T00:00:00Z
    let auth = TwoLoopAuthority::new(
        "rvisor.internal",
        ts_2055,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let worker = SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w9")).unwrap();
    let leaf = auth
        .issue_leaf(&worker, ts_2055, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf");

    let parsed = ParsedCert::from_der(leaf.cert_chain_der[0].as_ref()).expect("parse leaf");
    assert!(!parsed.is_ca);
    assert_eq!(parsed.not_before_unix_secs, ts_2055);
    assert_eq!(parsed.not_after_unix_secs, ts_2055 + DEFAULT_LEAF_TTL_SECS);
    assert_eq!(parsed.spiffe_id().unwrap(), worker);

    // Valid chain verifies
    let bundle = auth.trust_bundle_store().current();
    let inters: Vec<&[u8]> = leaf.cert_chain_der[1..]
        .iter()
        .map(|c| c.as_ref())
        .collect();
    assert_eq!(
        bundle
            .verify_leaf_chain(leaf.cert_chain_der[0].as_ref(), &inters, ts_2055 + 60)
            .expect("verify chain"),
        worker
    );

    // Tampering with signature bytes fails verification
    let mut tampered = leaf.cert_chain_der[0].as_ref().to_vec();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(
        bundle
            .verify_leaf_chain(&tampered, &inters, ts_2055 + 60)
            .is_err()
    );
}

// ============================================================================
// 3. Real Loopback TCP TLS 1.3 mTLS Integration & Two-Loop Rotation Tests
// ============================================================================

/// Runs a single loopback TLS 1.3 mTLS handshake + ping/pong exchange and returns
/// `(server_observed_client_svid, client_observed_server_svid)`.
fn run_mtls_handshake(
    server_cfg: Arc<rustls::ServerConfig>,
    client_cfg: Arc<rustls::ClientConfig>,
) -> Result<(SvidId, SvidId), String> {
    let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| format!("bind failed: {e}"))?;
    let addr = listener
        .local_addr()
        .map_err(|e| format!("local_addr failed: {e}"))?;

    let server_handle = thread::spawn(move || -> Result<SvidId, String> {
        let (tcp, _) = listener.accept().map_err(|e| format!("accept: {e}"))?;
        let conn =
            ServerConnection::new(server_cfg).map_err(|e| format!("server conn init: {e}"))?;
        let mut tls = StreamOwned::new(conn, tcp);
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf)
            .map_err(|e| format!("server read: {e}"))?;
        if &buf != b"ping" {
            return Err(format!("unexpected client payload: {buf:?}"));
        }
        let client_svid =
            peer_svid_from_server_conn(&tls.conn).map_err(|e| format!("peer svid: {e}"))?;
        tls.write_all(b"pong")
            .map_err(|e| format!("server write: {e}"))?;
        tls.flush().map_err(|e| format!("server flush: {e}"))?;
        Ok(client_svid)
    });

    let tcp = std::net::TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
    let sni = ServerName::try_from("rvisor.internal").expect("valid sni");
    let conn =
        ClientConnection::new(client_cfg, sni).map_err(|e| format!("client conn init: {e}"))?;
    let mut tls = StreamOwned::new(conn, tcp);

    let client_res = (|| -> Result<SvidId, String> {
        tls.write_all(b"ping")
            .map_err(|e| format!("client write: {e}"))?;
        tls.flush().map_err(|e| format!("client flush: {e}"))?;
        let mut buf = [0u8; 4];
        tls.read_exact(&mut buf)
            .map_err(|e| format!("client read: {e}"))?;
        if &buf != b"pong" {
            return Err(format!("unexpected server payload: {buf:?}"));
        }
        peer_svid_from_client_conn(&tls.conn).map_err(|e| format!("server svid: {e}"))
    })();

    let server_res = server_handle
        .join()
        .map_err(|_| "server thread panicked".to_string())?;

    match (server_res, client_res) {
        (Ok(c_id), Ok(s_id)) => Ok((c_id, s_id)),
        (Err(se), Err(ce)) => Err(format!("server={se}; client={ce}")),
        (Err(se), Ok(_)) => Err(format!("server={se}")),
        (Ok(_), Err(ce)) => Err(format!("client={ce}")),
    }
}

#[test]
fn mtls_loopback_mutual_auth_and_rejections() {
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
        SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap();
    let worker_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-1")).unwrap();
    let edge_id = SvidId::from_role("rvisor.internal", &SvidRole::edge("us-west", "e-1")).unwrap();

    let server_leaf = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let worker_leaf = auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let edge_leaf = auth.issue_leaf(&edge_id, now - 60, 3600).unwrap();

    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf).unwrap());
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());
    let edge_resolver = Arc::new(RotatingSvidStore::new(&edge_leaf).unwrap());

    // Server allows only Worker role in us-west; Client allows only Api role.
    let server_cfg = build_mtls_server_config(
        server_resolver.clone(),
        bundle_store.clone(),
        PeerPolicy::roles_in_region("rvisor.internal", "us-west", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let worker_cfg = build_mtls_client_config(
        worker_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Api]),
    )
    .unwrap();

    // 1. Happy path: mutual authentication succeeds & peer SvidIds extracted on both sides.
    let (obs_client, obs_server) =
        run_mtls_handshake(server_cfg.clone(), worker_cfg).expect("mTLS handshake should succeed");
    assert_eq!(obs_client, worker_id);
    assert_eq!(obs_server, server_id);

    // 2. Disallowed SvidRole (Edge connecting to Worker-only server) is rejected at handshake.
    let edge_cfg = build_mtls_client_config(
        edge_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Api]),
    )
    .unwrap();
    assert!(
        run_mtls_handshake(server_cfg.clone(), edge_cfg).is_err(),
        "disallowed role must fail handshake"
    );

    // 3. Untrusted CA is rejected at handshake.
    let rogue_auth = TwoLoopAuthority::new(
        "rvisor.internal",
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    let rogue_leaf = rogue_auth.issue_leaf(&worker_id, now - 60, 3600).unwrap();
    let rogue_resolver = Arc::new(RotatingSvidStore::new(&rogue_leaf).unwrap());
    let rogue_cfg = build_mtls_client_config(
        rogue_resolver,
        bundle_store.clone(),
        PeerPolicy::any_in_trust_domain("rvisor.internal"),
    )
    .unwrap();
    assert!(
        run_mtls_handshake(server_cfg.clone(), rogue_cfg).is_err(),
        "untrusted CA must fail handshake"
    );

    // 4. Expired leaf SVID is rejected at handshake.
    let expired_leaf = auth.issue_leaf(&worker_id, now - 7200, 3600).unwrap(); // expired 1 hour ago
    let expired_resolver = Arc::new(RotatingSvidStore::new(&expired_leaf).unwrap());
    let expired_cfg = build_mtls_client_config(
        expired_resolver,
        bundle_store,
        PeerPolicy::any_in_trust_domain("rvisor.internal"),
    )
    .unwrap();
    assert!(
        run_mtls_handshake(server_cfg, expired_cfg).is_err(),
        "expired leaf must fail handshake"
    );
}

#[test]
fn mtls_live_two_loop_intermediate_and_leaf_rotation_zero_downtime() {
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
        SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap();
    let client_a_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-old")).unwrap();
    let client_b_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-new")).unwrap();

    // Initial leaves under Intermediate G1
    let server_leaf_g1 = auth.issue_leaf(&server_id, now - 60, 3600).unwrap();
    let client_a_leaf_g1 = auth.issue_leaf(&client_a_id, now - 60, 3600).unwrap();

    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf_g1).unwrap());
    let client_a_resolver = Arc::new(RotatingSvidStore::new(&client_a_leaf_g1).unwrap());

    // Build ServerConfig and ClientConfig ONCE — never rebuilt during rotation!
    let server_cfg = build_mtls_server_config(
        server_resolver.clone(),
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Worker]),
    )
    .unwrap();
    let client_a_cfg = build_mtls_client_config(
        client_a_resolver.clone(),
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Api]),
    )
    .unwrap();

    // Baseline: G1 <-> G1
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_a_cfg.clone()).unwrap();
    assert_eq!(c, client_a_id);
    assert_eq!(s, server_id);

    // Loop 1: Rotate Intermediate CA to G2 (G1 stays valid during overlap window)
    auth.rotate_intermediate(now - 30, DEFAULT_INTERMEDIATE_TTL_SECS)
        .unwrap();

    // Mint new leaf for client B under G2 while server is still on G1 -> New-CA client <-> Old-CA server
    let client_b_leaf_g2 = auth.issue_leaf(&client_b_id, now - 30, 3600).unwrap();
    let client_b_resolver = Arc::new(RotatingSvidStore::new(&client_b_leaf_g2).unwrap());
    let client_b_cfg = build_mtls_client_config(
        client_b_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_trust_domain("rvisor.internal", [SvidRoleKind::Api]),
    )
    .unwrap();
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_b_cfg.clone())
        .expect("new-CA client <-> old-CA server must succeed during overlap");
    assert_eq!(c, client_b_id);
    assert_eq!(s, server_id);

    // Loop 2: Hot-swap server leaf to G2 without restarting ServerConfig -> Old-CA client <-> New-CA server
    let server_leaf_g2 = auth.issue_leaf(&server_id, now - 30, 3600).unwrap();
    server_resolver.update(&server_leaf_g2).unwrap();
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_a_cfg.clone())
        .expect("old-CA client <-> new-CA server must succeed during overlap");
    assert_eq!(c, client_a_id);
    assert_eq!(s, server_id);

    // New-CA client <-> New-CA server
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_b_cfg.clone())
        .expect("new-CA client <-> new-CA server must succeed");
    assert_eq!(c, client_b_id);
    assert_eq!(s, server_id);

    // Retire old Intermediate CA G1: old-CA client A is now rejected immediately, while G2 client B succeeds!
    auth.retire_previous_intermediate();
    assert!(
        run_mtls_handshake(server_cfg.clone(), client_a_cfg.clone()).is_err(),
        "retired intermediate CA leaf must be rejected"
    );
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_b_cfg.clone())
        .expect("active G2 client must still succeed after G1 retirement");
    assert_eq!(c, client_b_id);
    assert_eq!(s, server_id);

    // Hot-swap client A to a G2 leaf without rebuilding ClientConfig -> succeeds again!
    let client_a_leaf_g2 = auth.issue_leaf(&client_a_id, now - 10, 3600).unwrap();
    client_a_resolver.update(&client_a_leaf_g2).unwrap();
    let (c, s) =
        run_mtls_handshake(server_cfg, client_a_cfg).expect("rotated client A leaf must succeed");
    assert_eq!(c, client_a_id);
    assert_eq!(s, server_id);
}

#[test]
fn mtls_root_ca_rotation_overlap_and_retirement() {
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
        SvidId::from_role("rvisor.internal", &SvidRole::api("us-west", "api-1")).unwrap();
    let client_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w-1")).unwrap();

    let client_leaf_r1 = auth.issue_leaf(&client_id, now - 60, 3600).unwrap();
    let client_resolver = Arc::new(RotatingSvidStore::new(&client_leaf_r1).unwrap());

    // Rotate Root CA to R2 (trust bundle now carries both R1 and R2 anchors)
    auth.rotate_root(
        now - 30,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .unwrap();
    assert_eq!(bundle_store.current().anchors().len(), 2);

    let server_leaf_r2 = auth.issue_leaf(&server_id, now - 30, 3600).unwrap();
    let server_resolver = Arc::new(RotatingSvidStore::new(&server_leaf_r2).unwrap());

    let server_verifier = Arc::new(
        SvidClientCertVerifier::new(
            bundle_store.clone(),
            PeerPolicy::any_in_trust_domain("rvisor.internal"),
        )
        .with_time_override(now),
    );
    let client_verifier = Arc::new(
        SvidServerCertVerifier::new(
            bundle_store.clone(),
            PeerPolicy::any_in_trust_domain("rvisor.internal"),
        )
        .with_time_override(now),
    );
    let server_cfg =
        build_mtls_server_config_with_verifier(server_resolver, server_verifier).unwrap();
    let client_cfg =
        build_mtls_client_config_with_verifier(client_resolver.clone(), client_verifier).unwrap();

    // During overlap: R1 client <-> R2 server succeeds
    let (c, s) = run_mtls_handshake(server_cfg.clone(), client_cfg.clone())
        .expect("R1 client <-> R2 server must succeed during Root overlap");
    assert_eq!(c, client_id);
    assert_eq!(s, server_id);

    // Retire R1: R1 client is now rejected, R2 client succeeds
    auth.retire_previous_root();
    assert_eq!(bundle_store.current().anchors().len(), 1);
    assert!(run_mtls_handshake(server_cfg.clone(), client_cfg.clone()).is_err());

    let client_leaf_r2 = auth.issue_leaf(&client_id, now - 10, 3600).unwrap();
    client_resolver.update(&client_leaf_r2).unwrap();
    let (c, s) = run_mtls_handshake(server_cfg, client_cfg).unwrap();
    assert_eq!(c, client_id);
    assert_eq!(s, server_id);
}

// ============================================================================
// 4. Per-Hyperscaler NodeAttestor Implementations & AttestorRegistry
// ============================================================================

#[test]
fn static_token_attestor_single_use_and_ttl() {
    let clock = Arc::new(AtomicI64::new(1_700_000_000));
    let clock_clone = clock.clone();
    let attestor =
        StaticTokenAttestor::new().with_clock(move || clock_clone.load(Ordering::SeqCst));

    let id_one = SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w1")).unwrap();
    let id_ttl = SvidId::from_role("rvisor.internal", &SvidRole::worker("us-west", "w2")).unwrap();

    attestor.add_token(b"join-secret-once".to_vec(), id_one.clone(), None, true);
    attestor.add_token(
        b"join-secret-ttl".to_vec(),
        id_ttl.clone(),
        Some(1_700_000_060),
        false,
    );

    assert_eq!(attestor.provider(), "static-token");
    assert_eq!(attestor.attest(b"join-secret-once").unwrap(), id_one);
    // Second use of single-use token fails
    assert!(matches!(
        attestor.attest(b"join-secret-once"),
        Err(AttestationError::InvalidEvidence(_))
    ));
    // Wrong token fails
    assert!(attestor.attest(b"wrong-token").is_err());

    // TTL token succeeds before expiry and can be reused
    assert_eq!(attestor.attest(b"join-secret-ttl").unwrap(), id_ttl);
    assert_eq!(attestor.attest(b"join-secret-ttl").unwrap(), id_ttl);

    // Advance clock past expiry
    clock.store(1_700_000_061, Ordering::SeqCst);
    assert!(attestor.attest(b"join-secret-ttl").is_err());
}

#[test]
fn bare_metal_key_attestor_verifies_signature_freshness_and_nonce() {
    let now = 1_700_000_000i64;
    let attestor = BareMetalKeyAttestor::new(30).with_clock(move || now);
    assert_eq!(attestor.provider(), "bare-metal");

    let host_mat = Ed25519KeyMaterial::generate().unwrap();
    let host_kp = Ed25519KeyPair::from_pkcs8(host_mat.pkcs8_der()).unwrap();
    let host_id = SvidId::from_role("rvisor.internal", &SvidRole::worker("dc-1", "bm-01")).unwrap();
    attestor.register_host("bm-01", *host_mat.public_key(), host_id.clone());

    // Valid challenge
    let ev = BareMetalEvidence::sign("bm-01", now - 5, [7u8; 16], &host_kp);
    let wire = ev.encode().unwrap();
    assert_eq!(attestor.attest(&wire).unwrap(), host_id);

    // Replayed nonce rejected
    assert!(attestor.attest(&wire).is_err());

    // Outside freshness window rejected
    let stale = BareMetalEvidence::sign("bm-01", now - 60, [8u8; 16], &host_kp);
    assert!(attestor.attest(&stale.encode().unwrap()).is_err());

    // Wrong key rejected
    let rogue_mat = Ed25519KeyMaterial::generate().unwrap();
    let rogue_kp = Ed25519KeyPair::from_pkcs8(rogue_mat.pkcs8_der()).unwrap();
    let bad_sig = BareMetalEvidence::sign("bm-01", now, [9u8; 16], &rogue_kp);
    assert!(attestor.attest(&bad_sig.encode().unwrap()).is_err());

    // Unregistered host rejected
    let unknown = BareMetalEvidence::sign("bm-99", now, [10u8; 16], &host_kp);
    assert!(attestor.attest(&unknown.encode().unwrap()).is_err());
}

#[test]
fn aws_iid_attestor_verifies_signature_policy_and_freshness() {
    // 2025-05-01T12:00:00Z
    let now = 1_746_100_800i64;
    let trust_mat = Ed25519KeyMaterial::generate().unwrap();
    let trust_kp = Ed25519KeyPair::from_pkcs8(trust_mat.pkcs8_der()).unwrap();

    let attestor = AwsIidAttestor::new(AwsIidConfig {
        trust_domain: "rvisor.internal".into(),
        trust_key: AwsIidTrustKey::Ed25519(*trust_mat.public_key()),
        allowed_regions: HashSet::from(["us-west-2".into()]),
        allowed_account_ids: HashSet::from(["123456789012".into()]),
        max_document_age_secs: 600,
        max_future_skew_secs: 30,
    })
    .unwrap()
    .with_clock(move || now);
    assert_eq!(attestor.provider(), "aws");

    let valid_doc = br#"{
        "accountId": "123456789012",
        "architecture": "arm64",
        "availabilityZone": "us-west-2a",
        "instanceId": "i-0abc1234def567890",
        "instanceType": "c7g.4xlarge",
        "pendingTime": "2025-05-01T11:55:00Z",
        "region": "us-west-2"
    }"#;
    let ev = AwsIidEvidence::sign_ed25519(valid_doc.as_slice(), &trust_kp);
    let svid = attestor
        .attest(&ev.encode().unwrap())
        .expect("valid AWS IID");
    assert_eq!(
        svid.to_spiffe_uri(),
        "spiffe://rvisor.internal/region/us-west-2/worker/i-0abc1234def567890"
    );

    // Wrong accountId rejected
    let bad_acct = br#"{"accountId":"999999999999","instanceId":"i-0abc1234def567890","pendingTime":"2025-05-01T11:55:00Z","region":"us-west-2"}"#;
    let ev_bad_acct = AwsIidEvidence::sign_ed25519(bad_acct.as_slice(), &trust_kp);
    assert!(attestor.attest(&ev_bad_acct.encode().unwrap()).is_err());

    // Wrong region rejected
    let bad_region = br#"{"accountId":"123456789012","instanceId":"i-0abc1234def567890","pendingTime":"2025-05-01T11:55:00Z","region":"eu-west-1"}"#;
    let ev_bad_region = AwsIidEvidence::sign_ed25519(bad_region.as_slice(), &trust_kp);
    assert!(attestor.attest(&ev_bad_region.encode().unwrap()).is_err());

    // Stale pendingTime rejected (1 hour old > 600s)
    let stale_doc = br#"{"accountId":"123456789012","instanceId":"i-0abc1234def567890","pendingTime":"2025-05-01T10:55:00Z","region":"us-west-2"}"#;
    let ev_stale = AwsIidEvidence::sign_ed25519(stale_doc.as_slice(), &trust_kp);
    assert!(attestor.attest(&ev_stale.encode().unwrap()).is_err());

    // Tampered document fails signature check
    let mut bad_sig_ev = AwsIidEvidence::sign_ed25519(valid_doc.as_slice(), &trust_kp);
    bad_sig_ev.signature[0] ^= 0xff;
    assert!(attestor.attest(&bad_sig_ev.encode().unwrap()).is_err());

    // Registry dispatch across all three providers
    let static_att = Arc::new(StaticTokenAttestor::new());
    let static_id =
        SvidId::from_role("rvisor.internal", &SvidRole::worker("dev", "local-1")).unwrap();
    static_att.add_token(b"dev-tok".to_vec(), static_id.clone(), None, false);

    let bm_att = Arc::new(BareMetalKeyAttestor::new(60).with_clock(move || now));
    let bm_mat = Ed25519KeyMaterial::generate().unwrap();
    let bm_kp = Ed25519KeyPair::from_pkcs8(bm_mat.pkcs8_der()).unwrap();
    let bm_id = SvidId::from_role("rvisor.internal", &SvidRole::worker("dc-1", "bm-7")).unwrap();
    bm_att.register_host("bm-7", *bm_mat.public_key(), bm_id.clone());
    let bm_wire = BareMetalEvidence::sign("bm-7", now, [42u8; 16], &bm_kp)
        .encode()
        .unwrap();

    let mut registry = AttestorRegistry::new();
    registry.register(Arc::new(attestor));
    registry.register(static_att);
    registry.register(bm_att);

    assert_eq!(registry.attest("aws", &ev.encode().unwrap()).unwrap(), svid);
    assert_eq!(
        registry.attest("static-token", b"dev-tok").unwrap(),
        static_id
    );
    assert_eq!(registry.attest("bare-metal", &bm_wire).unwrap(), bm_id);
    assert_eq!(
        registry.attest("gcp", b"anything"),
        Err(AttestationError::Unconfigured)
    );
}

// ============================================================================
// 5. Signed Direct Interactive Attach Tickets & Key Rotation
// ============================================================================

#[test]
fn attach_ticket_issue_verify_rotation_and_enforcements() {
    let key1 = AttachTicketKeyPair::generate(1).unwrap();
    let key2 = AttachTicketKeyPair::generate(2).unwrap();

    let issuer = AttachTicketIssuer::new(key1.clone());
    let verifier = AttachTicketVerifier::new([key1.public_key()]);

    let job_id = JobId::new(3, 987_654);
    let epoch = PlacementEpoch(7);
    let issued_at = 1_750_000_000_000u64;
    let claims = AttachTicketClaims::with_default_ttl(
        job_id,
        42,
        epoch,
        AttachTicketKind::Pty,
        0xdead_beef_cafe_babe_0123_4567_89ab_cdef,
        "10.0.1.42:9443",
        issued_at,
    );
    assert_eq!(claims.exp_unix_ms, issued_at + DEFAULT_ATTACH_TICKET_TTL_MS);

    let token1 = issuer.issue(&claims).unwrap();
    // Compact URL-safe base64url (no padding)
    assert!(token1.len() < 256);
    assert!(
        token1
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    );

    let opts = AttachTicketVerifyOptions::at(issued_at + 10_000)
        .with_job_id(job_id)
        .with_epoch(epoch)
        .with_target_addr("10.0.1.42:9443")
        .with_kind(AttachTicketKind::Pty);
    let verified = verifier.verify(&token1, &opts).expect("valid ticket");
    assert_eq!(verified, claims);

    // Key rotation: add key2 to verifier, rotate issuer to key2 -> both token1 and token2 verify!
    verifier.add_key(key2.public_key());
    issuer.rotate_key(key2);

    let exec_claims = AttachTicketClaims::with_default_ttl(
        job_id,
        42,
        epoch,
        AttachTicketKind::Exec,
        12345,
        "edge-us-west.internal:443",
        issued_at + 5_000,
    );
    let token2 = issuer.issue(&exec_claims).unwrap();
    assert_eq!(verifier.verify(&token1, &opts).unwrap(), claims);
    assert_eq!(
        verifier
            .verify(
                &token2,
                &AttachTicketVerifyOptions::at(issued_at + 10_000)
                    .with_kind(AttachTicketKind::Exec)
            )
            .unwrap(),
        exec_claims
    );

    // Retire key1 -> token1 fails with UnknownKeyId(1), token2 still verifies
    assert!(verifier.remove_key(1));
    assert_eq!(
        verifier.verify(&token1, &opts),
        Err(TicketError::UnknownKeyId(1))
    );
    assert!(
        verifier
            .verify(&token2, &AttachTicketVerifyOptions::at(issued_at + 10_000))
            .is_ok()
    );

    // Expiration enforced
    assert_eq!(
        verifier.verify(
            &token2,
            &AttachTicketVerifyOptions::at(exec_claims.exp_unix_ms + 1)
        ),
        Err(TicketError::Expired)
    );

    // Tampered token rejected
    let mut tampered_chars: Vec<u8> = token2.as_bytes().to_vec();
    let idx = tampered_chars.len() - 2;
    tampered_chars[idx] = if tampered_chars[idx] == b'A' {
        b'B'
    } else {
        b'A'
    };
    let tampered = String::from_utf8(tampered_chars).unwrap();
    assert_eq!(
        verifier.verify(
            &tampered,
            &AttachTicketVerifyOptions::at(issued_at + 10_000)
        ),
        Err(TicketError::InvalidSignature)
    );

    // Claim mismatches rejected
    assert!(matches!(
        verifier.verify(
            &token2,
            &AttachTicketVerifyOptions::at(issued_at + 10_000).with_job_id(JobId::new(9, 1))
        ),
        Err(TicketError::ClaimMismatch(_))
    ));
    assert!(matches!(
        verifier.verify(
            &token2,
            &AttachTicketVerifyOptions::at(issued_at + 10_000).with_epoch(PlacementEpoch(99))
        ),
        Err(TicketError::ClaimMismatch(_))
    ));
    assert!(matches!(
        verifier.verify(
            &token2,
            &AttachTicketVerifyOptions::at(issued_at + 10_000).with_target_addr("10.0.1.99:9443")
        ),
        Err(TicketError::ClaimMismatch(_))
    ));

    // Bounded token size enforced
    let oversized = "A".repeat(MAX_ATTACH_TICKET_LEN + 1);
    assert_eq!(
        verifier.verify(&oversized, &AttachTicketVerifyOptions::at(issued_at)),
        Err(TicketError::TooLarge)
    );
}
