#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    RotatingSvidStore, ServiceMtlsClientConfig, ServiceMtlsConnector, ServiceMtlsError,
    ServiceMtlsListener, ServiceMtlsServerConfig, ServicePemBootstrap, SvidId, SvidPemPaths,
    SvidRole, SvidRoleKind, TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const REGION: &str = "us-west";

fn new_authority(td: &str) -> TwoLoopAuthority {
    let now = now_unix_secs();
    TwoLoopAuthority::new(
        td,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority")
}

fn issue_leaf(auth: &TwoLoopAuthority, role: &SvidRole) -> LeafSvid {
    let id = SvidId::from_role(auth.trust_domain(), role).expect("valid role SVID");
    auth.active_intermediate()
        .issue_leaf(&id, now_unix_secs(), DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf")
}

#[test]
fn listener_and_connector_happy_path_roundtrip() {
    let auth = new_authority(TRUST_DOMAIN);
    let server_leaf = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"));
    let client_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-7"));

    let server_cfg = ServiceMtlsServerConfig::new(
        TRUST_DOMAIN,
        REGION,
        vec![SvidRoleKind::Worker],
        Arc::new(RotatingSvidStore::new(&server_leaf).unwrap()),
        auth.trust_bundle_store(),
    );
    let listener = ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), server_cfg)
        .expect("bind mTLS listener");
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let (mut stream, peer) = listener.accept().expect("accept client");
        assert_eq!(peer.role_kind, SvidRoleKind::Worker);
        assert_eq!(peer.region, REGION);
        assert_eq!(peer.peer_id, "worker-7");
        assert_eq!(peer.shard(), None);

        let mut buf = [0u8; 4];
        stream.read_exact(&mut buf).expect("read ping");
        assert_eq!(&buf, b"ping");
        stream.write_all(b"pong").expect("write pong");
        stream.flush().unwrap();
    });

    let client_cfg = ServiceMtlsClientConfig::new(
        TRUST_DOMAIN,
        Some(REGION.to_owned()),
        vec![SvidRoleKind::Scheduler],
        Arc::new(RotatingSvidStore::new(&client_leaf).unwrap()),
        auth.trust_bundle_store(),
    );
    let connector = ServiceMtlsConnector::new(client_cfg).expect("build connector");
    let (mut client_stream, server_peer) = connector.connect(addr).expect("connect to server");
    assert_eq!(server_peer.role_kind, SvidRoleKind::Scheduler);
    assert_eq!(server_peer.peer_id, "sched-1");
    assert_eq!(server_peer.region, REGION);

    client_stream.write_all(b"ping").unwrap();
    client_stream.flush().unwrap();
    let mut reply = [0u8; 4];
    client_stream.read_exact(&mut reply).unwrap();
    assert_eq!(&reply, b"pong");

    server_thread.join().unwrap();
}

#[test]
fn rejects_unauthorized_role_and_wrong_region() {
    let auth = new_authority(TRUST_DOMAIN);
    let server_leaf = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"));
    let bad_role_leaf = issue_leaf(&auth, &SvidRole::edge(REGION, "edge-1"));
    let wrong_region_leaf = issue_leaf(&auth, &SvidRole::worker("eu-central", "worker-9"));

    let server_cfg = ServiceMtlsServerConfig::new(
        TRUST_DOMAIN,
        REGION,
        vec![SvidRoleKind::Worker],
        Arc::new(RotatingSvidStore::new(&server_leaf).unwrap()),
        auth.trust_bundle_store(),
    );
    let listener = ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), server_cfg)
        .expect("bind listener");
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        // Expect two rejected handshakes.
        assert!(listener.accept().is_err());
        assert!(listener.accept().is_err());
    });

    for leaf in [bad_role_leaf, wrong_region_leaf] {
        let client_cfg = ServiceMtlsClientConfig::new(
            TRUST_DOMAIN,
            Some(REGION.to_owned()),
            vec![SvidRoleKind::Scheduler],
            Arc::new(RotatingSvidStore::new(&leaf).unwrap()),
            auth.trust_bundle_store(),
        );
        let connector = ServiceMtlsConnector::new(client_cfg).unwrap();
        let res = connector.connect(addr);
        // TLS 1.3 client handshake may finish before server sends alert; a subsequent read fails.
        if let Ok((mut s, _)) = res {
            let mut b = [0u8; 1];
            assert!(s.read_exact(&mut b).is_err());
        }
    }

    server_thread.join().unwrap();
}

#[test]
fn rejects_wrong_trust_domain_and_empty_allowed_roles() {
    let auth_a = new_authority("td-a.test");
    let auth_b = new_authority("td-b.test");
    let server_leaf = issue_leaf(&auth_a, &SvidRole::scheduler(REGION, "sched-1"));
    let client_leaf = issue_leaf(&auth_b, &SvidRole::worker(REGION, "worker-1"));

    // Empty allowed_roles on server config is rejected immediately.
    let empty_cfg = ServiceMtlsServerConfig::new(
        "td-a.test",
        REGION,
        vec![],
        Arc::new(RotatingSvidStore::new(&server_leaf).unwrap()),
        auth_a.trust_bundle_store(),
    );
    assert!(matches!(
        ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), empty_cfg),
        Err(ServiceMtlsError::EmptyAllowedRoles)
    ));

    // Cross-trust-domain client is rejected by the listener.
    let server_cfg = ServiceMtlsServerConfig::new(
        "td-a.test",
        REGION,
        vec![SvidRoleKind::Worker],
        Arc::new(RotatingSvidStore::new(&server_leaf).unwrap()),
        auth_a.trust_bundle_store(),
    );
    let listener = ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), server_cfg)
        .expect("bind listener");
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        assert!(listener.accept().is_err());
    });

    let client_cfg = ServiceMtlsClientConfig::new(
        "td-b.test",
        Some(REGION.to_owned()),
        vec![SvidRoleKind::Scheduler],
        Arc::new(RotatingSvidStore::new(&client_leaf).unwrap()),
        auth_b.trust_bundle_store(),
    );
    let connector = ServiceMtlsConnector::new(client_cfg).unwrap();
    assert!(connector.connect(addr).is_err());

    server_thread.join().unwrap();
}

#[test]
fn custom_peer_validator_enforces_log_shard() {
    let auth = new_authority(TRUST_DOMAIN);
    let server_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-0", "node-1"));
    let same_shard_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-0", "node-2"));
    let wrong_shard_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-9", "node-3"));

    let server_cfg = ServiceMtlsServerConfig::new(
        TRUST_DOMAIN,
        REGION,
        vec![SvidRoleKind::Log],
        Arc::new(RotatingSvidStore::new(&server_leaf).unwrap()),
        auth.trust_bundle_store(),
    )
    .with_peer_validator(|peer| {
        if peer.shard() == Some("shard-0") {
            Ok(())
        } else {
            Err(format!("unexpected shard {:?}", peer.shard()))
        }
    });

    let listener = ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), server_cfg)
        .expect("bind listener");
    let addr = listener.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        // First connection: matching shard succeeds.
        let (mut s, peer) = listener.accept().expect("matching shard accepted");
        assert_eq!(peer.shard(), Some("shard-0"));
        assert_eq!(peer.peer_id, "node-2");
        s.write_all(b"ok").unwrap();
        s.flush().unwrap();

        // Second connection: wrong shard rejected by custom peer validator.
        let err = listener.accept().expect_err("wrong shard rejected");
        assert!(matches!(err, ServiceMtlsError::PeerRejected(_)));
    });

    let ok_client = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        TRUST_DOMAIN,
        Some(REGION.to_owned()),
        vec![SvidRoleKind::Log],
        Arc::new(RotatingSvidStore::new(&same_shard_leaf).unwrap()),
        auth.trust_bundle_store(),
    ))
    .unwrap();
    let (mut s, peer) = ok_client.connect(addr).unwrap();
    assert_eq!(peer.shard(), Some("shard-0"));
    let mut buf = [0u8; 2];
    s.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"ok");

    let bad_client = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        TRUST_DOMAIN,
        Some(REGION.to_owned()),
        vec![SvidRoleKind::Log],
        Arc::new(RotatingSvidStore::new(&wrong_shard_leaf).unwrap()),
        auth.trust_bundle_store(),
    ))
    .unwrap();
    let _ = bad_client.connect(addr);

    server_thread.join().unwrap();
}

#[test]
fn zero_downtime_leaf_rotation_and_pem_bootstrap_reload() {
    let auth = new_authority(TRUST_DOMAIN);
    let server_leaf_1 = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"));
    let server_leaf_2 = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"));
    let client_leaf_1 = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-1"));
    let client_leaf_2 = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-2"));

    let dir = tempfile::tempdir().unwrap();
    let paths = SvidPemPaths::new(
        dir.path().join("leaf.pem"),
        dir.path().join("key.pem"),
        dir.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    write_svid_pem_files(&paths, &client_leaf_1, &auth.trust_bundle_store().current()).unwrap();

    // Wrong region on PEM bootstrap fails closed.
    assert!(matches!(
        ServicePemBootstrap::load_from_paths(paths.clone(), TRUST_DOMAIN, "eu-west"),
        Err(ServiceMtlsError::RegionMismatch { .. })
    ));

    let loaded = ServicePemBootstrap::load_from_paths(paths.clone(), TRUST_DOMAIN, REGION).unwrap();
    assert_eq!(loaded.local_svid, client_leaf_1.svid_id);

    let server_cfg = ServiceMtlsServerConfig::new(
        TRUST_DOMAIN,
        REGION,
        vec![SvidRoleKind::Worker],
        Arc::new(RotatingSvidStore::new(&server_leaf_1).unwrap()),
        auth.trust_bundle_store(),
    );
    let listener = ServiceMtlsListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)), server_cfg)
        .expect("bind listener");
    let addr = listener.local_addr().unwrap();

    // Rotate server leaf in-place without rebinding.
    listener.install_leaf(&server_leaf_2).unwrap();
    assert_eq!(listener.leaf_rotations(), 1);

    let connector = ServiceMtlsConnector::new(ServiceMtlsClientConfig::new(
        TRUST_DOMAIN,
        Some(REGION.to_owned()),
        vec![SvidRoleKind::Api],
        Arc::clone(&loaded.resolver),
        loaded.trust_bundle.clone(),
    ))
    .unwrap();

    let server_thread = thread::spawn(move || {
        let (_, peer1) = listener.accept().unwrap();
        assert_eq!(peer1.peer_id, "worker-1");
        let (_, peer2) = listener.accept().unwrap();
        assert_eq!(peer2.peer_id, "worker-2");
    });

    // Connection 1 uses client_leaf_1.
    let (_s1, _) = connector.connect(addr).unwrap();

    // Overwrite PEM files with client_leaf_2 and hot-reload via reloader.
    write_svid_pem_files(&paths, &client_leaf_2, &auth.trust_bundle_store().current()).unwrap();
    #[cfg(unix)]
    let _reload_handle = loaded
        .spawn_reloader(Some(Duration::from_millis(20)))
        .expect("spawn PEM reloader");
    // Also trigger synchronous reload so test doesn't depend on timer jitter.
    loaded.reloader().reload_now().expect("reload PEM");

    // Connection 2 immediately presents client_leaf_2.
    let (_s2, _) = connector.connect(addr).unwrap();

    server_thread.join().unwrap();
}
