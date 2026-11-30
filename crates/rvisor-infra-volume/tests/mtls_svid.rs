#![forbid(unsafe_code)]

//! End-to-end TLS 1.3 mTLS X.509-SVID integration tests for `rvisor-infra-volume` (`RVVM`).

use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rustls_pki_types::ServerName;
use rvisor_blob::LocalDirStore;
use rvisor_infra_svid::{
    AllowedPeers, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config, extract_peer_svid,
    now_unix_secs,
};
use rvisor_infra_volume::{
    BoundAddress, ListenEndpoint, LocalWalVolumeLog, ManualClock, VOLUME_PROTO_VERSION,
    VolumeClient, VolumeConfig, VolumeError, VolumeRequest, VolumeResponse, VolumeServer,
    VolumeService, VolumeServiceConfig,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west-2";
const TIMEOUT: Duration = Duration::from_secs(5);

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-vol-mtls-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &PathBuf {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn make_service(dir: &TempDir) -> Arc<VolumeService> {
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob store"));
    let log = Arc::new(LocalWalVolumeLog::open(dir.path().join("state")).expect("open wal"));
    let clock = Arc::new(ManualClock::new(1_000));
    Arc::new(
        VolumeService::open(store, log, clock, None, VolumeServiceConfig::default())
            .expect("open volume service"),
    )
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from("volume.rvisor.internal").expect("valid server name")
}

fn tcp_addr(bound: &BoundAddress) -> SocketAddr {
    match bound {
        BoundAddress::Tcp(addr) => *addr,
        #[cfg(unix)]
        BoundAddress::Unix(p) => panic!("expected TCP bound address, got unix://{}", p.display()),
    }
}

fn new_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

#[test]
fn volume_mtls_handshake_and_rpc_roundtrip() {
    let dir = TempDir::new("roundtrip");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle: TrustBundleStore = authority.trust_bundle_store();

    let server_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-0", "node-1"))
        .expect("server SVID");
    let worker_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-1"))
        .expect("worker SVID");

    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let worker_leaf = authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue worker leaf");

    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));
    let worker_store = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker store"));

    let server_policy: AllowedPeers =
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]);
    let client_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]);

    let server_tls = build_mtls_server_config(server_store, trust_bundle.clone(), server_policy)
        .expect("build server tls");
    let client_tls = build_mtls_client_config(worker_store, trust_bundle, client_policy)
        .expect("build client tls");

    // Verify fail-closed behavior: Unix domain socket listener rejects TLS configuration.
    #[cfg(unix)]
    {
        let unix_path = dir.path().join("vol.sock");
        let unix_server = VolumeServer::bind(ListenEndpoint::Unix(unix_path), make_service(&dir))
            .expect("bind unix server");
        let err = unix_server
            .with_tls_config(Arc::clone(&server_tls))
            .err()
            .expect("unix server must reject TLS config");
        assert!(
            matches!(err, VolumeError::InvalidArgument(_)),
            "expected InvalidArgument for Unix+TLS, got {err:?}"
        );
    }

    let svc = make_service(&dir);
    let server = VolumeServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), svc)
        .expect("bind tcp volume server")
        .with_tls_config(server_tls)
        .expect("enable tls")
        .spawn();
    let addr = tcp_addr(server.bound_addr());

    // Zero timeout must be rejected cleanly before connecting.
    let zero_err = VolumeClient::connect_tcp_tls_timeout(
        addr,
        Duration::ZERO,
        server_name(),
        Arc::clone(&client_tls),
    )
    .err()
    .expect("zero timeout must fail");
    assert!(matches!(zero_err, VolumeError::InvalidArgument(_)));

    // Connect over mTLS 1.3 and verify peer SVID.
    let mut client =
        VolumeClient::connect_tcp_tls_timeout(addr, TIMEOUT, server_name(), client_tls)
            .expect("mTLS connect");
    let peer_svid = extract_peer_svid(client.peer_certificates()).expect("extract server SVID");
    assert_eq!(peer_svid, server_svid_id);

    // Protocol handshake + volume RPC + QueryAllGcRoots round-trip.
    let negotiated = client.handshake().expect("RVVM handshake over mTLS");
    assert_eq!(negotiated, VOLUME_PROTO_VERSION);

    let create_resp = client
        .call(
            0,
            1,
            VolumeRequest::CreateVolume {
                volume_id: 42,
                config: VolumeConfig {
                    tenant_id: 7,
                    ..VolumeConfig::default()
                },
            },
        )
        .expect("CreateVolume over mTLS");
    assert!(matches!(
        create_resp,
        VolumeResponse::VolumeCreated { volume_id: 42, .. }
    ));

    let roots = client
        .query_all_gc_roots(1024)
        .expect("QueryAllGcRoots over mTLS");
    assert!(
        !roots.is_empty(),
        "newly created volume should contribute its root blob to GC roots"
    );

    server.shutdown();
}

#[test]
fn volume_mtls_rejects_unauthorized_peer_untrusted_ca_and_plaintext() {
    let dir = TempDir::new("reject");
    let now = now_unix_secs();
    let authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let server_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-0", "node-1"))
        .expect("server SVID");
    let worker_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-1"))
        .expect("worker SVID");
    let edge_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge(REGION, "edge-1")).expect("edge SVID");

    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf");
    let worker_leaf = authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("worker leaf");
    let edge_leaf = authority
        .issue_leaf(&edge_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("edge leaf");

    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));
    let worker_store = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker store"));
    let edge_store = Arc::new(RotatingSvidStore::new(&edge_leaf).expect("edge store"));

    // Server authorizes ONLY Worker role in REGION.
    let server_tls = build_mtls_server_config(
        server_store,
        trust_bundle.clone(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]),
    )
    .expect("server tls");

    let client_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]);
    let authorized_client_tls =
        build_mtls_client_config(worker_store, trust_bundle.clone(), client_policy.clone())
            .expect("authorized client tls");
    let unauthorized_edge_tls =
        build_mtls_client_config(edge_store, trust_bundle.clone(), client_policy.clone())
            .expect("edge client tls");

    // Client signed by a completely separate, untrusted CA.
    let rogue_authority = new_authority(now);
    let rogue_leaf = rogue_authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("rogue worker leaf");
    let rogue_store = Arc::new(RotatingSvidStore::new(&rogue_leaf).expect("rogue store"));
    // Rogue client trusts the server's CA so failure is guaranteed to be server rejecting the rogue client.
    let rogue_client_tls = build_mtls_client_config(rogue_store, trust_bundle, client_policy)
        .expect("rogue client tls");

    let server = VolumeServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        make_service(&dir),
    )
    .expect("bind tcp volume server")
    .with_tls_config(server_tls)
    .expect("enable tls")
    .spawn();
    let addr = tcp_addr(server.bound_addr());

    // (a) Unauthorized SvidRole (Edge when server allows only Worker) must be rejected.
    let edge_res =
        VolumeClient::connect_tcp_tls_timeout(addr, TIMEOUT, server_name(), unauthorized_edge_tls)
            .and_then(|mut c| c.handshake());
    assert!(
        edge_res.is_err(),
        "unauthorized Edge SVID must be rejected by server"
    );

    // (b) Client signed by an untrusted CA must be rejected.
    let rogue_res =
        VolumeClient::connect_tcp_tls_timeout(addr, TIMEOUT, server_name(), rogue_client_tls)
            .and_then(|mut c| c.handshake());
    assert!(
        rogue_res.is_err(),
        "client signed by untrusted CA must be rejected by server"
    );

    // (c) Plaintext TCP client against mTLS server must fail cleanly without wedging the server.
    let mut plain = VolumeClient::connect_tcp_timeout(addr, TIMEOUT).expect("raw TCP connect");
    plain
        .set_timeouts(Some(TIMEOUT), Some(TIMEOUT))
        .expect("set plain timeouts");
    assert!(
        plain.handshake().is_err(),
        "plaintext RVVM handshake against mTLS server must fail"
    );
    drop(plain);

    // Subsequent authorized mTLS client must still succeed cleanly.
    let mut ok_client =
        VolumeClient::connect_tcp_tls_timeout(addr, TIMEOUT, server_name(), authorized_client_tls)
            .expect("authorized mTLS connect after rejections");
    assert_eq!(
        ok_client.handshake().expect("handshake"),
        VOLUME_PROTO_VERSION
    );
    let roots = ok_client.query_all_gc_roots(128).expect("QueryAllGcRoots");
    assert!(roots.is_empty());

    server.shutdown();
}

#[test]
fn volume_mtls_zero_downtime_leaf_and_ca_rotation() {
    let dir = TempDir::new("rotation");
    let now = now_unix_secs();
    let mut authority = new_authority(now);
    let trust_bundle = authority.trust_bundle_store();

    let server_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::log(REGION, "vol-0", "node-1"))
        .expect("server SVID");
    let worker_svid_id = SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker(REGION, "worker-1"))
        .expect("worker SVID");

    let server_leaf_1 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 1");
    let worker_leaf_1 = authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("worker leaf 1");

    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf_1).expect("server store"));
    let worker_store = Arc::new(RotatingSvidStore::new(&worker_leaf_1).expect("worker store"));

    // Keep an un-rotated old-CA client store to verify cut-over rejection after old CA is retired.
    let stale_old_ca_store =
        Arc::new(RotatingSvidStore::new(&worker_leaf_1).expect("stale client store"));

    let server_tls = build_mtls_server_config(
        Arc::clone(&server_store),
        trust_bundle.clone(),
        PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Worker]),
    )
    .expect("server tls");
    let client_policy = PeerPolicy::roles_in_region(TRUST_DOMAIN, REGION, [SvidRoleKind::Log]);
    let client_tls = build_mtls_client_config(
        Arc::clone(&worker_store),
        trust_bundle.clone(),
        client_policy.clone(),
    )
    .expect("client tls");
    let stale_old_ca_client_tls =
        build_mtls_client_config(stale_old_ca_store, trust_bundle, client_policy)
            .expect("stale client tls");

    let server = VolumeServer::bind(
        ListenEndpoint::Tcp("127.0.0.1:0".into()),
        make_service(&dir),
    )
    .expect("bind tcp volume server")
    .with_tls_config(server_tls)
    .expect("enable tls")
    .spawn();
    let addr = tcp_addr(server.bound_addr());

    // Initial connection before any rotation.
    let mut c1 = VolumeClient::connect_tcp_tls_timeout(
        addr,
        TIMEOUT,
        server_name(),
        Arc::clone(&client_tls),
    )
    .expect("initial mTLS connect");
    assert_eq!(c1.handshake().expect("c1 handshake"), VOLUME_PROTO_VERSION);
    let cert_1 = c1.peer_certificates().expect("peer certs")[0]
        .as_ref()
        .to_vec();
    drop(c1);

    // (a) Loop-2 leaf rotation on both server and client WITHOUT restarting VolumeServerHandle.
    let server_leaf_2 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 2");
    let worker_leaf_2 = authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("worker leaf 2");
    server_store
        .update(&server_leaf_2)
        .expect("rotate server leaf");
    worker_store
        .update(&worker_leaf_2)
        .expect("rotate worker leaf");

    let mut c2 = VolumeClient::connect_tcp_tls_timeout(
        addr,
        TIMEOUT,
        server_name(),
        Arc::clone(&client_tls),
    )
    .expect("post-leaf-rotation mTLS connect");
    assert_eq!(c2.handshake().expect("c2 handshake"), VOLUME_PROTO_VERSION);
    let cert_2 = c2.peer_certificates().expect("peer certs")[0]
        .as_ref()
        .to_vec();
    assert_ne!(
        cert_1, cert_2,
        "server must present the newly rotated leaf certificate without restart"
    );
    assert_eq!(
        extract_peer_svid(c2.peer_certificates()).expect("peer svid"),
        server_svid_id
    );
    drop(c2);

    // (b) Loop-1 CA rotation: add new Root+Intermediate CA to TrustBundleStore (overlap window),
    // issue new leaves under new CA, then drop old CA from TrustBundleStore.
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .expect("rotate root CA");

    let server_leaf_3 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("server leaf 3 under new CA");
    let worker_leaf_3 = authority
        .issue_leaf(&worker_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("worker leaf 3 under new CA");
    server_store
        .update(&server_leaf_3)
        .expect("update server leaf to new CA");
    worker_store
        .update(&worker_leaf_3)
        .expect("update worker leaf to new CA");

    // During overlap, both old-CA and new-CA clients succeed.
    let mut c_overlap_new = VolumeClient::connect_tcp_tls_timeout(
        addr,
        TIMEOUT,
        server_name(),
        Arc::clone(&client_tls),
    )
    .expect("overlap new-CA connect");
    assert_eq!(
        c_overlap_new.handshake().expect("overlap new-CA handshake"),
        VOLUME_PROTO_VERSION
    );
    drop(c_overlap_new);

    let mut c_overlap_old = VolumeClient::connect_tcp_tls_timeout(
        addr,
        TIMEOUT,
        server_name(),
        Arc::clone(&stale_old_ca_client_tls),
    )
    .expect("overlap old-CA connect");
    assert_eq!(
        c_overlap_old.handshake().expect("overlap old-CA handshake"),
        VOLUME_PROTO_VERSION
    );
    drop(c_overlap_old);

    // Retire old CA from TrustBundleStore without restarting the server.
    authority.retire_previous_root();

    // New-CA client continues to succeed.
    let mut c_post_retire =
        VolumeClient::connect_tcp_tls_timeout(addr, TIMEOUT, server_name(), client_tls)
            .expect("post-retire new-CA connect");
    assert_eq!(
        c_post_retire.handshake().expect("post-retire handshake"),
        VOLUME_PROTO_VERSION
    );
    assert!(
        c_post_retire
            .query_all_gc_roots(128)
            .expect("QueryAllGcRoots after CA rotation")
            .is_empty()
    );
    drop(c_post_retire);

    // Old-CA client must now be rejected.
    let stale_res = VolumeClient::connect_tcp_tls_timeout(
        addr,
        TIMEOUT,
        server_name(),
        stale_old_ca_client_tls,
    )
    .and_then(|mut c| c.handshake());
    assert!(
        stale_res.is_err(),
        "old-CA client must be rejected after retiring old CA from TrustBundleStore"
    );

    server.shutdown();
}
