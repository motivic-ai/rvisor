use super::*;
use rvisor_infra_svid::{TrustBundle, now_unix_secs, write_svid_pem_files};
use std::net::TcpListener;

struct MockTlsStream {
    pending_tls: Vec<u8>,
    flushed: Vec<u8>,
}

impl PendingWrite for MockTlsStream {
    fn wants_write(&self) -> bool {
        !self.pending_tls.is_empty()
    }
}

impl Write for MockTlsStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Simulate rustls::Stream::write absorbing payload into internal ciphertext buffer
        // without flushing it to the socket yet.
        self.pending_tls.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushed.append(&mut self.pending_tls);
        Ok(())
    }
}

#[test]
fn buffered_conn_has_pending_write_tracks_inner_wants_write_on_large_bypass() {
    let mock = MockTlsStream {
        pending_tls: Vec::new(),
        flushed: Vec::new(),
    };
    let mut conn = BufferedConn::new(mock, 4096, 4096);
    assert!(!conn.has_pending_write());

    // Write >= wcap (4096) bypasses `wbuf` and writes directly into `stream`.
    let large = vec![0xABu8; 8192];
    conn.write_all(&large).expect("write_all");
    assert!(
        conn.wbuf.is_empty(),
        "large write should bypass BufferedConn::wbuf"
    );
    assert!(
        conn.has_pending_write(),
        "has_pending_write must be true when inner stream wants_write()"
    );

    conn.flush().expect("flush");
    assert!(!conn.has_pending_write());
    assert_eq!(conn.get_ref().flushed.len(), 8192);
}

#[test]
fn complete_client_handshake_classifies_stalled_peer_as_timeout() {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let _accept = std::thread::spawn(move || {
        let (_s, _) = listener.accept().expect("accept");
        // Hold socket open without sending ServerHello until test finishes.
        std::thread::sleep(Duration::from_millis(500));
    });

    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        rvisor_infra_svid::now_unix_secs(),
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let role = rvisor_infra_svid::SvidRole::worker("us-west", "w1");
    let svid_id = rvisor_infra_svid::SvidId::from_role("rvisor.test", &role).expect("svid_id");
    let leaf = authority
        .issue_leaf(
            &svid_id,
            rvisor_infra_svid::now_unix_secs(),
            rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
        )
        .expect("leaf");
    let resolver = Arc::new(rvisor_infra_svid::RotatingSvidStore::new(&leaf).expect("store"));
    let client_cfg = rvisor_infra_svid::build_mtls_client_config(
        resolver,
        authority.trust_bundle_store(),
        rvisor_infra_svid::PeerPolicy::any_in_trust_domain("rvisor.test"),
    )
    .expect("client_cfg");

    let stream = TcpStream::connect(addr).expect("connect");
    let res = complete_client_handshake(
        client_cfg,
        default_tls_server_name(),
        stream,
        Duration::from_millis(80),
    );
    assert!(
        matches!(res, Err(DataError::Timeout(_))),
        "expected DataError::Timeout on stalled TLS peer, got {res:?}"
    );
}

fn make_test_data_raft_mtls() -> (rvisor_infra_svid::TwoLoopAuthority, DataRaftPeerMtlsConfig) {
    let now = rvisor_infra_svid::now_unix_secs();
    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let role = SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1");
    let svid_id = SvidId::from_role("rvisor.test", &role).expect("svid_id");
    let leaf = authority
        .issue_leaf(&svid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .expect("leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("store"));
    let cfg = DataRaftPeerMtlsConfig::new(
        "rvisor.test",
        "us-west",
        resolver,
        authority.trust_bundle_store(),
    );
    (authority, cfg)
}

#[test]
fn data_raft_peer_mtls_config_validation_and_rotate_leaf() {
    let (authority, base) = make_test_data_raft_mtls();

    // Empty trust_domain
    let mut bad_td = base.clone();
    bad_td.trust_domain = "   ".into();
    assert!(matches!(bad_td.build(), Err(DataError::InvalidArgument(_))));

    // Empty region
    let mut bad_region = base.clone();
    bad_region.region = String::new();
    assert!(matches!(
        bad_region.build(),
        Err(DataError::InvalidArgument(_))
    ));

    // Empty expected_shard
    let bad_shard = base.clone().with_expected_shard("");
    assert!(matches!(
        bad_shard.build(),
        Err(DataError::InvalidArgument(_))
    ));

    // Zero handshake_timeout
    let bad_timeout = base.clone().with_handshake_timeout(Duration::ZERO);
    assert!(matches!(
        bad_timeout.build(),
        Err(DataError::InvalidArgument(_))
    ));

    // Invalid SNI server_name
    let bad_sni = base.clone().with_server_name("not a valid sni host!");
    assert!(matches!(
        bad_sni.build(),
        Err(DataError::InvalidArgument(_))
    ));

    // Valid build + custom server name + custom timeout
    let custom = base
        .clone()
        .with_expected_shard("data")
        .with_server_name("data-raft.us-west.internal")
        .with_handshake_timeout(Duration::from_secs(3));
    let built = custom.build().expect("valid DataRaftPeerMtlsConfig::build");
    assert_eq!(built.server_name(), "data-raft.us-west.internal");

    // rotate_leaf swaps the active leaf SVID cleanly
    let now = rvisor_infra_svid::now_unix_secs();
    let next_id = SvidId::from_role(
        "rvisor.test",
        &SvidRole::log("us-west", DEFAULT_DATA_SVID_SHARD, "node-1"),
    )
    .expect("next svid_id");
    let next_leaf = authority
        .issue_leaf(&next_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .expect("next leaf");
    custom
        .rotate_leaf(&next_leaf)
        .expect("rotate_leaf should succeed");
}

#[test]
fn verify_data_raft_peer_checks_trust_domain_region_role_and_shard() {
    let ok = SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
    assert!(verify_data_raft_peer(&ok, "rvisor.test", "us-west", "data").is_ok());

    let wrong_td =
        SvidId::from_role("other.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
    assert!(verify_data_raft_peer(&wrong_td, "rvisor.test", "us-west", "data").is_err());

    let wrong_region =
        SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "data", "n1")).unwrap();
    assert!(verify_data_raft_peer(&wrong_region, "rvisor.test", "us-west", "data").is_err());

    let wrong_shard =
        SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "0", "n1")).unwrap();
    assert!(verify_data_raft_peer(&wrong_shard, "rvisor.test", "us-west", "data").is_err());

    let wrong_role = SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
    assert!(verify_data_raft_peer(&wrong_role, "rvisor.test", "us-west", "data").is_err());
}

fn temp_dir(label: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-data-tls-unit-{label}-"))
        .tempdir()
        .expect("create temp dir")
}

fn write_pem_bundle(
    dir: &Path,
    prefix: &str,
    leaf: &LeafSvid,
    bundle: &TrustBundle,
) -> (std::path::PathBuf, std::path::PathBuf, std::path::PathBuf) {
    let cert_path = dir.join(format!("{prefix}.crt.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let ca_path = dir.join(format!("{prefix}.ca.pem"));
    let paths = SvidPemPaths::new(&cert_path, &key_path, &ca_path, bundle.trust_domain());
    write_svid_pem_files(&paths, leaf, bundle).expect("write svid pem files");
    (cert_path, key_path, ca_path)
}

#[test]
fn parse_svid_role_list_parses_dedups_and_rejects_invalid() {
    let roles =
        parse_svid_role_list("worker, log, Worker, API, autoscaler").expect("valid role list");
    assert_eq!(
        roles,
        vec![
            SvidRoleKind::Worker,
            SvidRoleKind::Log,
            SvidRoleKind::Api,
            SvidRoleKind::Autoscaler,
        ]
    );
    let all = parse_svid_role_list("worker,switch,edge,api,scheduler,log,membership,autoscaler")
        .expect("all 8 roles");
    assert_eq!(all.as_slice(), &DEFAULT_DATA_CLIENT_ROLES);

    assert!(parse_svid_role_list("").is_err());
    assert!(parse_svid_role_list("   ").is_err());
    assert!(parse_svid_role_list("worker,").is_err());
    assert!(parse_svid_role_list(",worker").is_err());
    assert!(parse_svid_role_list("worker,,log").is_err());
    assert!(parse_svid_role_list("worker,unknown").is_err());
}

#[test]
fn data_node_mtls_from_pem_maps_canonical_errors_and_checks_role() {
    let dir = temp_dir("pem-loader");
    let now = now_unix_secs();
    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let bundle = authority.trust_bundle_store().current();
    let issue = |prefix: &str, role: SvidRole| {
        let id = SvidId::from_role("rvisor.test", &role).unwrap();
        let leaf = authority
            .issue_leaf(&id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        (id, write_pem_bundle(dir.path(), prefix, &leaf, &bundle))
    };

    let (valid_id, (cert_p, key_p, ca_p)) = issue("valid", SvidRole::log("us-west", "data", "n1"));
    let missing = dir.path().join("does-not-exist.pem");
    assert!(matches!(
        DataNodeMtlsConfig::from_pem_files(
            &missing,
            &key_p,
            &ca_p,
            "rvisor.test",
            "us-west",
            "data",
            true
        ),
        Err(DataError::InvalidArgument(_))
    ));

    for (name, role) in [
        ("worker", SvidRole::worker("us-west", "w1")),
        ("wrong-shard", SvidRole::log("us-west", "0", "n1")),
        ("wrong-region", SvidRole::log("eu-west", "data", "n1")),
    ] {
        let (_, (c, k, ca)) = issue(name, role);
        assert!(matches!(
            DataNodeMtlsConfig::from_pem_files(&c, &k, &ca, "rvisor.test", "us-west", "data", true),
            Err(DataError::InvalidArgument(_))
        ));
        assert!(
            DataNodeMtlsConfig::from_pem_files(
                &c,
                &k,
                &ca,
                "rvisor.test",
                "us-west",
                "data",
                false
            )
            .is_ok()
        );
    }

    let loaded = DataNodeMtlsConfig::from_pem_files(
        &cert_p,
        &key_p,
        &ca_p,
        "rvisor.test",
        "us-west",
        "data",
        true,
    )
    .expect("valid PEM files should load");
    assert_eq!(loaded.trust_domain(), "rvisor.test");
    assert_eq!(loaded.region(), "us-west");
    assert_eq!(loaded.expected_shard(), "data");
    assert_eq!(loaded.resolver().current_svid_id(), valid_id);
    assert_eq!(
        loaded.trust_bundle().current().trust_domain(),
        "rvisor.test"
    );

    let load = |c: &Path, k: &Path, ca: &Path| {
        DataNodeMtlsConfig::from_pem_files(c, k, ca, "rvisor.test", "us-west", "data", true)
    };
    let bad_pem = dir.path().join("bad.pem");
    std::fs::write(&bad_pem, "not valid pem\n").unwrap();
    assert!(matches!(
        load(&cert_p, &bad_pem, &ca_p),
        Err(DataError::InvalidArgument(_))
    ));
    assert!(matches!(
        load(&cert_p, &key_p, &bad_pem),
        Err(DataError::InvalidArgument(_))
    ));

    let foreign = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("foreign authority");
    let (_, _, foreign_ca_p) = write_pem_bundle(
        dir.path(),
        "foreign",
        &foreign
            .issue_leaf(&valid_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap(),
        &foreign.trust_bundle_store().current(),
    );
    let Err(DataError::InvalidArgument(msg)) = load(&cert_p, &key_p, &foreign_ca_p) else {
        panic!("a leaf must not verify against another authority's bundle");
    };
    assert!(msg.contains(&cert_p.display().to_string()), "{msg}");
    assert!(msg.contains(&foreign_ca_p.display().to_string()), "{msg}");
}

#[test]
fn data_peer_shard_server_verifier_enforces_log_role_and_shard_across_regions() {
    let now = now_unix_secs();
    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");

    let verifier = DataPeerShardServerVerifier::new(
        authority.trust_bundle_store(),
        "rvisor.test",
        DEFAULT_DATA_SVID_SHARD,
    );
    let sni = default_tls_server_name();
    let unix_now = UnixTime::since_unix_epoch(Duration::from_secs(now as u64));

    // Remote region (eu-west) with shard="data" -> ALLOWED
    let remote_ok_id =
        SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "data", "n2")).unwrap();
    let remote_ok = authority
        .issue_leaf(&remote_ok_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    assert!(
        verifier
            .verify_server_cert(
                &remote_ok.cert_chain_der[0],
                &remote_ok.cert_chain_der[1..],
                &sni,
                &[],
                unix_now,
            )
            .is_ok()
    );

    // Wrong shard ("0") -> REJECTED
    let wrong_shard_id =
        SvidId::from_role("rvisor.test", &SvidRole::log("eu-west", "0", "n2")).unwrap();
    let wrong_shard = authority
        .issue_leaf(
            &wrong_shard_id,
            now,
            rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
        )
        .unwrap();
    assert!(
        verifier
            .verify_server_cert(
                &wrong_shard.cert_chain_der[0],
                &wrong_shard.cert_chain_der[1..],
                &sni,
                &[],
                unix_now,
            )
            .is_err()
    );

    // Non-Log role (Worker) -> REJECTED
    let worker_id = SvidId::from_role("rvisor.test", &SvidRole::worker("eu-west", "w1")).unwrap();
    let worker = authority
        .issue_leaf(&worker_id, now, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    assert!(
        verifier
            .verify_server_cert(
                &worker.cert_chain_der[0],
                &worker.cert_chain_der[1..],
                &sni,
                &[],
                unix_now,
            )
            .is_err()
    );
}

fn test_mtls_endpoints(
    authority: &rvisor_infra_svid::TwoLoopAuthority,
    role: &SvidRole,
    now: i64,
) -> (MtlsTcpAcceptor, MtlsTcpConnector) {
    let id = SvidId::from_role("rvisor.test", role).unwrap();
    let leaf = authority
        .issue_leaf(&id, now - 60, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).unwrap());
    let policy = PeerPolicy::roles_in_trust_domain("rvisor.test", [SvidRoleKind::Log]);
    let acceptor = MtlsTcpAcceptor::new(
        build_mtls_server_config(
            Arc::clone(&resolver),
            authority.trust_bundle_store(),
            policy.clone(),
        )
        .unwrap(),
    );
    let connector = MtlsTcpConnector::new(
        build_mtls_client_config(resolver, authority.trust_bundle_store(), policy).unwrap(),
    );
    (acceptor, connector)
}

fn handshake_presented_leaves(
    acceptor: &MtlsTcpAcceptor,
    connector: &MtlsTcpConnector,
) -> (Vec<u8>, Vec<u8>) {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    let acceptor = acceptor.clone();
    let srv = std::thread::spawn(move || {
        let (tcp, _) = listener.accept().expect("accept");
        let mut tls = acceptor.accept(tcp).expect("server accept");
        let mut byte = [0u8; 1];
        tls.read_exact(&mut byte).expect("read ping");
        let (conn, _sock) = tls.into_inner();
        conn.peer_certificates().unwrap()[0].as_ref().to_vec()
    });
    let mut cli = connector
        .connect(addr, DEFAULT_TLS_SERVER_NAME)
        .expect("client connect");
    cli.write_all(&[1]).expect("write ping");
    cli.flush().expect("flush ping");
    let (conn, _sock) = cli.into_inner();
    let server_leaf = conn.peer_certificates().unwrap()[0].as_ref().to_vec();
    let client_leaf = srv.join().expect("server thread");
    (server_leaf, client_leaf)
}

#[test]
fn data_node_mtls_config_reload_valid_and_fail_safe() {
    let dir = temp_dir("node-reload");
    let now = now_unix_secs();
    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now - 10_000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let bundle = authority.trust_bundle_store().current();

    let id1 = SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
    let leaf1 = authority
        .issue_leaf(&id1, now - 60, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf1_der = leaf1.cert_chain_der[0].as_ref().to_vec();
    let (cert_p, key_p, ca_p) = write_pem_bundle(dir.path(), "node", &leaf1, &bundle);

    let cfg = DataNodeMtlsConfig::from_pem_files(
        &cert_p,
        &key_p,
        &ca_p,
        "rvisor.test",
        "us-west",
        "data",
        true,
    )
    .expect("initial load");
    assert_eq!(cfg.resolver().current_svid_id(), id1);

    // Build all three transports once and verify they all share the reloaded stores.
    let rvdt_acceptor = MtlsTcpAcceptor::new(cfg.build_rvdt_server_tls().expect("rvdt tls"));
    let raft_peer = cfg.build_raft_peer_mtls().expect("raft peer tls");
    let remote_connector =
        MtlsTcpConnector::new(cfg.build_remote_region_client_tls().expect("remote tls"));
    let (peer_acceptor, peer_connector) =
        test_mtls_endpoints(&authority, &SvidRole::log("us-west", "data", "peer"), now);
    let (remote_acceptor, _) =
        test_mtls_endpoints(&authority, &SvidRole::log("eu-west", "data", "eu-1"), now);

    let assert_all_transports_present = |expected_der: &[u8]| {
        let (rvdt_srv, _) = handshake_presented_leaves(&rvdt_acceptor, &peer_connector);
        assert_eq!(rvdt_srv, expected_der, "RVDT server leaf mismatch");
        let (raft_srv, _) = handshake_presented_leaves(raft_peer.acceptor(), &peer_connector);
        assert_eq!(raft_srv, expected_der, "Raft acceptor leaf mismatch");
        let (_, raft_cli) = handshake_presented_leaves(&peer_acceptor, raft_peer.connector());
        assert_eq!(raft_cli, expected_der, "Raft connector leaf mismatch");
        let (_, remote_cli) = handshake_presented_leaves(&remote_acceptor, &remote_connector);
        assert_eq!(
            remote_cli, expected_der,
            "remote-region client leaf mismatch"
        );
    };

    assert_all_transports_present(&leaf1_der);
    assert_eq!(
        cfg.reloader().reload_if_changed().expect("unchanged"),
        rvisor_infra_svid::PemReloadOutcome::Unchanged
    );

    // Valid reload swaps all three transports to leaf2.
    let id2 =
        SvidId::from_role("rvisor.test", &SvidRole::log("us-west", "data", "n1-rot")).unwrap();
    let leaf2 = authority
        .issue_leaf(&id2, now - 30, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let leaf2_der = leaf2.cert_chain_der[0].as_ref().to_vec();
    let _ = write_pem_bundle(dir.path(), "node", &leaf2, &bundle);
    assert_eq!(
        cfg.reloader().reload_if_changed().expect("valid reload"),
        rvisor_infra_svid::PemReloadOutcome::Swapped(id2.clone())
    );
    assert_eq!(cfg.resolver().current_svid_id(), id2);
    assert_all_transports_present(&leaf2_der);

    let anchor_ders = |c: &DataNodeMtlsConfig| -> Vec<Vec<u8>> {
        c.trust_bundle()
            .current()
            .anchors()
            .iter()
            .map(|a| a.raw_der.clone())
            .collect()
    };
    let initial_anchors = anchor_ders(&cfg);
    let assert_untouched = || {
        assert_eq!(cfg.resolver().current_svid_id(), id2);
        assert_eq!(anchor_ders(&cfg), initial_anchors);
    };

    // Unreadable file, corrupt PEM, expired leaf, wrong trust domain, and wrong role/region/shard
    // all fail before touching either store, leaving all three transports on leaf2.
    std::fs::remove_file(&cert_p).unwrap();
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    std::fs::write(&cert_p, "corrupt").unwrap();
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    let expired_leaf = authority.issue_leaf(&id2, now - 7200, 60).unwrap();
    let _ = write_pem_bundle(dir.path(), "node", &expired_leaf, &bundle);
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    let foreign_td_ca = rvisor_infra_svid::TwoLoopAuthority::new(
        "other.test",
        now - 1000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("foreign_td_ca");
    let foreign_td_id =
        SvidId::from_role("other.test", &SvidRole::log("us-west", "data", "n1")).unwrap();
    let foreign_td_leaf = foreign_td_ca
        .issue_leaf(
            &foreign_td_id,
            now - 60,
            rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
        )
        .unwrap();
    let _ = write_pem_bundle(
        dir.path(),
        "node",
        &foreign_td_leaf,
        &foreign_td_ca.trust_bundle_store().current(),
    );
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    let other_ca = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now - 1000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("other_ca");
    let other_bundle = other_ca.trust_bundle_store().current();
    for role in [
        SvidRole::worker("us-west", "w1"),
        SvidRole::log("us-west", "0", "n1"),
        SvidRole::log("eu-west", "data", "n1"),
    ] {
        let bad_id = SvidId::from_role("rvisor.test", &role).unwrap();
        let bad_leaf = other_ca
            .issue_leaf(&bad_id, now - 60, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let _ = write_pem_bundle(dir.path(), "node", &bad_leaf, &other_bundle);
        assert!(matches!(
            cfg.reloader().reload_if_changed(),
            Err(PemSvidError::ReloadFailed(_))
        ));
        assert_untouched();
    }

    assert_all_transports_present(&leaf2_der);
}

#[test]
fn data_node_mtls_config_reload_without_log_role_requirement() {
    let dir = temp_dir("node-reload-no-log-role");
    let now = now_unix_secs();
    let authority = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now - 10_000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("authority");
    let bundle = authority.trust_bundle_store().current();

    let id1 = SvidId::from_role("rvisor.test", &SvidRole::worker("us-west", "w1")).unwrap();
    let leaf1 = authority
        .issue_leaf(&id1, now - 60, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let (cert_p, key_p, ca_p) = write_pem_bundle(dir.path(), "node", &leaf1, &bundle);

    let cfg = DataNodeMtlsConfig::from_pem_files(
        &cert_p,
        &key_p,
        &ca_p,
        "rvisor.test",
        "us-west",
        "data",
        false,
    )
    .expect("initial load with require_log_role=false");
    assert_eq!(cfg.resolver().current_svid_id(), id1);

    // Non-Log role, different shard, and different region all reload cleanly when
    // require_log_role == false.
    let mut last_id = id1;
    for role in [
        SvidRole::worker("us-west", "w2"),
        SvidRole::log("us-west", "0", "n2"),
        SvidRole::log("eu-west", "data", "n3"),
    ] {
        let next_id = SvidId::from_role("rvisor.test", &role).unwrap();
        let next_leaf = authority
            .issue_leaf(&next_id, now - 30, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
            .unwrap();
        let _ = write_pem_bundle(dir.path(), "node", &next_leaf, &bundle);
        assert_eq!(
            cfg.reloader().reload_if_changed().expect("reload allowed"),
            rvisor_infra_svid::PemReloadOutcome::Swapped(next_id.clone())
        );
        assert_eq!(cfg.resolver().current_svid_id(), next_id);
        last_id = next_id;
    }

    let anchor_ders = |c: &DataNodeMtlsConfig| -> Vec<Vec<u8>> {
        c.trust_bundle()
            .current()
            .anchors()
            .iter()
            .map(|a| a.raw_der.clone())
            .collect()
    };
    let initial_anchors = anchor_ders(&cfg);
    let assert_untouched = || {
        assert_eq!(cfg.resolver().current_svid_id(), last_id);
        assert_eq!(anchor_ders(&cfg), initial_anchors);
    };

    // Invalid PEM still fails safe.
    std::fs::write(&cert_p, "corrupt pem\n").unwrap();
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    // Untrusted CA (leaf signed by another authority against the current trust bundle) fails safe.
    let untrusted_ca = rvisor_infra_svid::TwoLoopAuthority::new(
        "rvisor.test",
        now - 1000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("untrusted_ca");
    let untrusted_leaf = untrusted_ca
        .issue_leaf(&last_id, now - 30, rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let _ = write_pem_bundle(dir.path(), "node", &untrusted_leaf, &bundle);
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();

    // Wrong trust domain still fails safe even with its matching bundle.
    let foreign_td_ca = rvisor_infra_svid::TwoLoopAuthority::new(
        "other.test",
        now - 1000,
        rvisor_infra_svid::DEFAULT_ROOT_TTL_SECS,
        rvisor_infra_svid::DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("foreign_td_ca");
    let foreign_id = SvidId::from_role("other.test", &SvidRole::worker("us-west", "w9")).unwrap();
    let foreign_leaf = foreign_td_ca
        .issue_leaf(
            &foreign_id,
            now - 30,
            rvisor_infra_svid::DEFAULT_LEAF_TTL_SECS,
        )
        .unwrap();
    let _ = write_pem_bundle(
        dir.path(),
        "node",
        &foreign_leaf,
        &foreign_td_ca.trust_bundle_store().current(),
    );
    assert!(cfg.reloader().reload_if_changed().is_err());
    assert_untouched();
}
