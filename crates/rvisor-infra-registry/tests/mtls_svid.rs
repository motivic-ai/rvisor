#![forbid(unsafe_code)]

//! End-to-end mTLS 1.3 X.509-SVID integration tests for `RegistryHttpServer`.

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls_pki_types::ServerName;
use rvisor_blob::{
    BlobId, BlobStore, FamilyArenaStore, IndexEnvelope, IndexKind, LocalDirStore, format_key,
    hex_encode,
};
use rvisor_infra_registry::{
    FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, ManifestRegistry, ManualClock, RegistryHttpServer,
    RegistryHttpServerHandle, RegistryMtlsClient,
};
use rvisor_infra_svid::{
    AllowedPeers, DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TrustBundleStore,
    TwoLoopAuthority, build_mtls_client_config, build_mtls_server_config, extract_peer_svid,
    now_unix_secs,
};

const TRUST_DOMAIN: &str = "rvisor.test";
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(label: &str) -> Self {
        let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-registry-mtls-{label}-{}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create unique temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock")
        .as_millis() as u64
}

fn put_manifest(store: &LocalDirStore, payload: &[u8], tag: &[u8]) -> (BlobId, BlobId) {
    let (data_id, _) = store.put_data(payload).expect("put data blob");
    let env = IndexEnvelope::new(IndexKind::Manifest, vec![data_id], tag.to_vec());
    let (manifest_id, _) = store.put_index(&env).expect("put manifest index");
    (manifest_id, data_id)
}

fn server_name() -> ServerName<'static> {
    ServerName::try_from("registry.internal").expect("valid server name")
}

fn spawn_mtls_registry(
    dir: &Path,
    tls_config: Arc<rustls::ServerConfig>,
) -> (Arc<LocalDirStore>, RegistryHttpServerHandle) {
    let blob_dir = dir.join("blobs");
    let state_dir = dir.join("state");

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let store = Arc::new(LocalDirStore::open(&blob_dir).expect("open LocalDirStore"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(&state_dir, clock.clone()).expect("open registry"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            live_roots,
            volume_roots,
            clock,
        )
        .expect("create GC"),
    );

    let handle = RegistryHttpServer::bind("127.0.0.1:0", registry, gc)
        .expect("bind registry HTTP server")
        .with_tls_config(tls_config)
        .spawn_until_stopped()
        .expect("spawn registry HTTP server");

    (store, handle)
}

#[test]
fn registry_mtls_handshake_and_http_routes() {
    let dir = TempDir::new("handshake-routes");
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority");
    let trust_bundle: TrustBundleStore = authority.trust_bundle_store();

    let server_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "registry-1")).expect("svid");
    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));

    let server_policy: PeerPolicy = AllowedPeers::roles_in_trust_domain(
        TRUST_DOMAIN,
        [SvidRoleKind::Worker, SvidRoleKind::Api],
    );
    let server_tls = build_mtls_server_config(server_store, trust_bundle.clone(), server_policy)
        .expect("build server mTLS config");

    let (store, server) = spawn_mtls_registry(dir.path(), server_tls);

    let client_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "api-1")).expect("svid");
    let client_leaf = authority
        .issue_leaf(&client_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf");
    let client_store = Arc::new(RotatingSvidStore::new(&client_leaf).expect("client store"));
    let client_policy = PeerPolicy::exact(server_svid_id.clone());
    let client_tls = build_mtls_client_config(client_store, trust_bundle, client_policy)
        .expect("build client mTLS config");

    let client = RegistryMtlsClient::new(
        server.local_addr(),
        server_name(),
        client_tls,
        CLIENT_TIMEOUT,
    )
    .expect("create mTLS client");

    // 1. GET /healthz + verify authenticated server SVID matches expected SvidId.
    let health = client
        .request("GET", "/healthz", &[])
        .expect("GET /healthz");
    assert_eq!(health.status, 200);
    assert_eq!(health.body, b"ok\n");
    let observed_server_svid =
        extract_peer_svid(Some(health.peer_certificates())).expect("extract server SVID");
    assert_eq!(observed_server_svid, server_svid_id);

    // 2. POST /v1/templates/app
    let (manifest_id, _data_id) = put_manifest(&store, b"template-app-payload", b"app-v1");
    let manifest_key = format_key(&manifest_id).expect("format manifest key");
    let post_body = format!("{{\"manifest\":\"{manifest_key}\",\"schema_epoch\":1}}");
    let post_resp = client
        .request("POST", "/v1/templates/app", post_body.as_bytes())
        .expect("POST /v1/templates/app");
    assert_eq!(post_resp.status, 200);
    let post_text = String::from_utf8(post_resp.body).expect("utf8 response");
    assert!(post_text.contains("\"name\":\"app\""), "body={post_text}");
    assert!(
        post_text.contains(&format!("\"current_manifest\":\"{manifest_key}\"")),
        "body={post_text}"
    );

    // 3. GET /v1/templates/app
    let get_resp = client
        .request("GET", "/v1/templates/app", &[])
        .expect("GET /v1/templates/app");
    assert_eq!(get_resp.status, 200);
    let get_text = String::from_utf8(get_resp.body).expect("utf8 response");
    assert!(get_text.contains("\"name\":\"app\""), "body={get_text}");
    assert!(
        get_text.contains(&format!("\"current_manifest\":\"{manifest_key}\"")),
        "body={get_text}"
    );

    // 4. POST /v1/gc/run
    let gc_resp = client
        .request("POST", "/v1/gc/run", &[])
        .expect("POST /v1/gc/run");
    assert_eq!(gc_resp.status, 200);
    let gc_text = String::from_utf8(gc_resp.body).expect("utf8 response");
    assert!(
        gc_text.contains("\"dangling_ref_count\":0"),
        "body={gc_text}"
    );
    assert!(gc_text.contains("\"root_count\":1"), "body={gc_text}");
}

#[test]
fn registry_mtls_rejects_unauthorized_peer_untrusted_ca_and_plaintext() {
    let dir = TempDir::new("reject-unauthorized");
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let trust_bundle = authority.trust_bundle_store();

    let server_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "registry-1")).expect("svid");
    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));
    let server_policy =
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Worker, SvidRoleKind::Api]);
    let server_tls = build_mtls_server_config(server_store, trust_bundle.clone(), server_policy)
        .expect("build server mTLS config");

    let (_store, server) = spawn_mtls_registry(dir.path(), server_tls);

    // (a) Unauthorized SvidRole (Edge is not in Worker/Api allowlist).
    let edge_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::edge("us-west", "edge-1")).expect("edge svid");
    let edge_leaf = authority
        .issue_leaf(&edge_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue edge leaf");
    let edge_store = Arc::new(RotatingSvidStore::new(&edge_leaf).expect("edge store"));
    let edge_tls = build_mtls_client_config(
        edge_store,
        trust_bundle.clone(),
        PeerPolicy::exact(server_svid_id.clone()),
    )
    .expect("build edge client config");
    let edge_client =
        RegistryMtlsClient::new(server.local_addr(), server_name(), edge_tls, CLIENT_TIMEOUT)
            .expect("edge client");
    assert!(
        edge_client.request("GET", "/healthz", &[]).is_err(),
        "unauthorized Edge SVID must be rejected by server PeerPolicy"
    );

    // (b) Client signed by an untrusted CA.
    let rogue_authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create rogue authority");
    let rogue_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker("us-west", "worker-rogue"))
            .expect("rogue svid");
    let rogue_leaf = rogue_authority
        .issue_leaf(&rogue_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue rogue leaf");
    let rogue_store = Arc::new(RotatingSvidStore::new(&rogue_leaf).expect("rogue store"));
    // Client trusts the real server bundle, but presents a leaf signed by the rogue CA.
    let rogue_tls = build_mtls_client_config(
        rogue_store,
        trust_bundle.clone(),
        PeerPolicy::exact(server_svid_id.clone()),
    )
    .expect("build rogue client config");
    let rogue_client = RegistryMtlsClient::new(
        server.local_addr(),
        server_name(),
        rogue_tls,
        CLIENT_TIMEOUT,
    )
    .expect("rogue client");
    assert!(
        rogue_client.request("GET", "/healthz", &[]).is_err(),
        "client signed by untrusted CA must be rejected"
    );

    // (c) Plaintext TCP HTTP request against mTLS server must fail cleanly without wedging.
    {
        let mut raw =
            TcpStream::connect_timeout(&server.local_addr(), CLIENT_TIMEOUT).expect("tcp connect");
        raw.set_read_timeout(Some(CLIENT_TIMEOUT))
            .expect("set read timeout");
        raw.set_write_timeout(Some(CLIENT_TIMEOUT))
            .expect("set write timeout");
        let _ =
            raw.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
        let _ = raw.flush();
        let mut resp_bytes = Vec::new();
        let _ = raw.read_to_end(&mut resp_bytes);
        assert!(
            !resp_bytes.starts_with(b"HTTP/1.1 200"),
            "plaintext HTTP must never succeed against an mTLS server"
        );
    }

    // Subsequent authorized mTLS request must still succeed cleanly.
    let ok_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker("us-west", "worker-ok")).expect("svid");
    let ok_leaf = authority
        .issue_leaf(&ok_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue ok leaf");
    let ok_store = Arc::new(RotatingSvidStore::new(&ok_leaf).expect("ok store"));
    let ok_tls =
        build_mtls_client_config(ok_store, trust_bundle, PeerPolicy::exact(server_svid_id))
            .expect("build ok client config");
    let ok_client =
        RegistryMtlsClient::new(server.local_addr(), server_name(), ok_tls, CLIENT_TIMEOUT)
            .expect("ok client");
    let health = ok_client
        .request("GET", "/healthz", &[])
        .expect("authorized GET /healthz after rejections");
    assert_eq!(health.status, 200);
    assert_eq!(health.body, b"ok\n");
}

#[test]
fn registry_mtls_zero_downtime_leaf_and_ca_rotation() {
    let dir = TempDir::new("zero-downtime-rotation");
    let now = now_unix_secs();
    let mut authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let trust_bundle = authority.trust_bundle_store();

    let server_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "registry-1")).expect("svid");
    let server_leaf_v1 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf v1");
    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf_v1).expect("server store"));
    let server_tls = build_mtls_server_config(
        Arc::clone(&server_store),
        trust_bundle.clone(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Api, SvidRoleKind::Worker]),
    )
    .expect("build server mTLS config");

    let (_store, server) = spawn_mtls_registry(dir.path(), server_tls);

    let client_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "api-1")).expect("svid");
    let client_leaf_v1 = authority
        .issue_leaf(&client_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf v1");
    let client_store = Arc::new(RotatingSvidStore::new(&client_leaf_v1).expect("client store"));
    let client_tls = build_mtls_client_config(
        Arc::clone(&client_store),
        trust_bundle.clone(),
        PeerPolicy::exact(server_svid_id.clone()),
    )
    .expect("build client mTLS config");
    let client = RegistryMtlsClient::new(
        server.local_addr(),
        server_name(),
        client_tls,
        CLIENT_TIMEOUT,
    )
    .expect("client");

    let r1 = client
        .request("GET", "/healthz", &[])
        .expect("initial GET /healthz");
    assert_eq!(r1.status, 200);
    let cert_v1 = r1.peer_certificates()[0].as_ref().to_vec();

    // (a) Loop-2 leaf rotation on both server and client without restarting RegistryHttpServer.
    let server_leaf_v2 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf v2");
    let client_leaf_v2 = authority
        .issue_leaf(&client_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf v2");
    server_store
        .update(&server_leaf_v2)
        .expect("rotate server leaf");
    client_store
        .update(&client_leaf_v2)
        .expect("rotate client leaf");

    let r2 = client
        .request("GET", "/healthz", &[])
        .expect("GET /healthz after Loop-2 leaf rotation");
    assert_eq!(r2.status, 200);
    assert_eq!(r2.body, b"ok\n");
    let cert_v2 = r2.peer_certificates()[0].as_ref().to_vec();
    assert_ne!(
        cert_v1, cert_v2,
        "server must present the newly rotated leaf certificate"
    );
    assert_eq!(
        extract_peer_svid(Some(r2.peer_certificates())).expect("extract server SVID"),
        server_svid_id
    );

    // (b) Loop-1 CA rotation (add new CA to TrustBundleStore, issue new leaves under new CA,
    // drop old CA from TrustBundleStore).
    // Keep a pinned old-CA client to verify overlap acceptance and post-retirement rejection.
    let old_ca_client_store =
        Arc::new(RotatingSvidStore::new(&client_leaf_v2).expect("old-ca client store"));
    let old_ca_client_tls = build_mtls_client_config(
        old_ca_client_store,
        trust_bundle.clone(),
        PeerPolicy::exact(server_svid_id.clone()),
    )
    .expect("build old-ca client config");
    let old_ca_client = RegistryMtlsClient::new(
        server.local_addr(),
        server_name(),
        old_ca_client_tls,
        CLIENT_TIMEOUT,
    )
    .expect("old-ca client");

    // Step 1: Add new Root CA + Intermediate CA to TrustBundleStore (overlap window).
    authority
        .rotate_root(now, DEFAULT_ROOT_TTL_SECS, DEFAULT_INTERMEDIATE_TTL_SECS)
        .expect("rotate Root CA");

    // Step 2: Issue new leaves under the new CA and hot-swap them into server & new client.
    let server_leaf_v3 = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf v3 under new CA");
    let client_leaf_v3 = authority
        .issue_leaf(&client_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue client leaf v3 under new CA");
    server_store
        .update(&server_leaf_v3)
        .expect("rotate server leaf to new CA");
    client_store
        .update(&client_leaf_v3)
        .expect("rotate client leaf to new CA");

    // During overlap, both old-CA client and new-CA client succeed.
    let r_overlap_old = old_ca_client
        .request("GET", "/healthz", &[])
        .expect("old-CA client must succeed during overlap window");
    assert_eq!(r_overlap_old.status, 200);
    let r_overlap_new = client
        .request("GET", "/healthz", &[])
        .expect("new-CA client must succeed during overlap window");
    assert_eq!(r_overlap_new.status, 200);

    // Step 3: Drop old CA from TrustBundleStore.
    authority.retire_previous_root();

    // New-CA client continues to succeed with zero downtime.
    let r_after_retire = client
        .request("GET", "/healthz", &[])
        .expect("new-CA client must succeed after retiring old CA");
    assert_eq!(r_after_retire.status, 200);
    assert_eq!(r_after_retire.body, b"ok\n");
    let cert_v3 = r_after_retire.peer_certificates()[0].as_ref().to_vec();
    assert_ne!(cert_v2, cert_v3, "server must present new-CA leaf");

    // Old-CA client is now rejected.
    assert!(
        old_ca_client.request("GET", "/healthz", &[]).is_err(),
        "old-CA client must be rejected after old CA is dropped from TrustBundleStore"
    );
}

#[test]
fn registry_mtls_client_bounds_trickling_and_eof_peers() {
    use std::net::TcpListener;
    use std::sync::atomic::AtomicBool;
    use std::thread;
    use std::time::Instant;

    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let worker_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::worker("us-west", "w-stall")).unwrap();
    let worker_leaf = authority
        .issue_leaf(&worker_id, now, DEFAULT_LEAF_TTL_SECS)
        .unwrap();
    let worker_tls = build_mtls_client_config(
        Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap()),
        authority.trust_bundle_store(),
        PeerPolicy::roles_in_trust_domain(TRUST_DOMAIN, [SvidRoleKind::Api]),
    )
    .unwrap();

    let stop = Arc::new(AtomicBool::new(false));

    let stall_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let stall_addr = stall_listener.local_addr().unwrap();
    stall_listener.set_nonblocking(true).unwrap();
    let stop_stall = Arc::clone(&stop);
    let stall_thread = thread::spawn(move || {
        let mut held = Vec::new();
        while !stop_stall.load(Ordering::Relaxed) {
            match stall_listener.accept() {
                Ok((mut s, _)) => {
                    let _ = s.set_nonblocking(false);
                    let _ = s.set_read_timeout(Some(Duration::from_millis(100)));
                    let mut buf = [0u8; 512];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(&[0x16]);
                    let _ = s.flush();
                    held.push(s);
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });

    let eof_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let eof_addr = eof_listener.local_addr().unwrap();
    eof_listener.set_nonblocking(true).unwrap();
    let stop_eof = Arc::clone(&stop);
    let eof_thread = thread::spawn(move || {
        while !stop_eof.load(Ordering::Relaxed) {
            match eof_listener.accept() {
                Ok((s, _)) => drop(s),
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    struct StopGuard {
        stop: Arc<AtomicBool>,
        joins: Vec<thread::JoinHandle<()>>,
    }
    impl Drop for StopGuard {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for j in self.joins.drain(..) {
                let _ = j.join();
            }
        }
    }
    let _guard = StopGuard {
        stop,
        joins: vec![stall_thread, eof_thread],
    };

    // 1. Trickling TLS peer must time out within bounded timeout.
    let stall_client = RegistryMtlsClient::new(
        stall_addr,
        server_name(),
        Arc::clone(&worker_tls),
        Duration::from_millis(250),
    )
    .unwrap();
    let start = Instant::now();
    let err = stall_client
        .request("GET", "/healthz", &[])
        .expect_err("trickling TLS peer must time out");
    assert!(
        start.elapsed() < Duration::from_millis(1500),
        "trickling registry TLS handshake exceeded timeout: elapsed={:?} err={err:?}",
        start.elapsed()
    );

    // 2. Immediate-EOF peer fails promptly without spinning.
    let eof_client =
        RegistryMtlsClient::new(eof_addr, server_name(), worker_tls, Duration::from_secs(2))
            .unwrap();
    let start = Instant::now();
    assert!(eof_client.request("GET", "/healthz", &[]).is_err());
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "immediate-EOF peer spun instead of failing immediately"
    );
}

#[test]
fn registry_mtls_enforces_per_endpoint_rbac_across_roles() {
    let dir = TempDir::new("mtls-rbac");
    let now = now_unix_secs();
    let authority = TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create authority");
    let trust_bundle = authority.trust_bundle_store();

    let server_svid_id =
        SvidId::from_role(TRUST_DOMAIN, &SvidRole::api("us-west", "registry-rbac")).expect("svid");
    let server_leaf = authority
        .issue_leaf(&server_svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue server leaf");
    let server_store = Arc::new(RotatingSvidStore::new(&server_leaf).expect("server store"));
    let server_policy = PeerPolicy::roles_in_region(
        TRUST_DOMAIN,
        "us-west",
        [
            SvidRoleKind::Api,
            SvidRoleKind::Worker,
            SvidRoleKind::Scheduler,
            SvidRoleKind::Autoscaler,
        ],
    );
    let server_tls = build_mtls_server_config(server_store, trust_bundle.clone(), server_policy)
        .expect("build server mTLS config");

    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let store = Arc::new(LocalDirStore::open(dir.path().join("blobs")).expect("open blob store"));
    let arena =
        Arc::new(FamilyArenaStore::open(dir.path().join("arena")).expect("open family arena"));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(dir.path().join("state"), clock.clone())
            .expect("open registry"),
    );
    let families = Arc::new(
        FamilyRegistry::open_or_create(dir.path().join("state"), clock.clone())
            .expect("open families"),
    );
    let live_roots = Arc::new(InMemoryLiveRootSource::new());
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&store) as Arc<dyn BlobStore>,
            live_roots,
            vol_roots,
            clock.clone(),
        )
        .expect("gc"),
    );
    let fam_gc = Arc::new(
        FamilyCollector::new(
            Arc::clone(&families),
            Arc::clone(&arena),
            clock,
            GcConfig::default().grace_period_g_ms,
            0.20,
        )
        .expect("fam gc"),
    );
    let server = RegistryHttpServer::bind("127.0.0.1:0", registry, gc)
        .expect("bind")
        .with_families(families, fam_gc)
        .with_tls_config(server_tls)
        .spawn_until_stopped()
        .expect("spawn");

    let make_client = |role: SvidRole| -> RegistryMtlsClient {
        let id = SvidId::from_role(TRUST_DOMAIN, &role).expect("client svid");
        let leaf = authority
            .issue_leaf(&id, now, DEFAULT_LEAF_TTL_SECS)
            .expect("issue leaf");
        let tls = build_mtls_client_config(
            Arc::new(RotatingSvidStore::new(&leaf).expect("store")),
            trust_bundle.clone(),
            PeerPolicy::exact(server_svid_id.clone()),
        )
        .expect("client tls");
        RegistryMtlsClient::new(server.local_addr(), server_name(), tls, CLIENT_TIMEOUT)
            .expect("client")
    };

    let api_client = make_client(SvidRole::api("us-west", "api-1"));
    let worker_client = make_client(SvidRole::worker("us-west", "worker-1"));
    let scheduler_client = make_client(SvidRole::scheduler("us-west", "sched-1"));
    let autoscaler_client = make_client(SvidRole::autoscaler("us-west", "auto-1"));

    // All authorized client roles can hit GET read & health endpoints.
    for client in [
        &api_client,
        &worker_client,
        &scheduler_client,
        &autoscaler_client,
    ] {
        assert_eq!(client.request("GET", "/healthz", &[]).unwrap().status, 200);
        assert_eq!(
            client.request("GET", "/v1/version", &[]).unwrap().status,
            200
        );
        assert_eq!(
            client.request("GET", "/v1/families", &[]).unwrap().status,
            200
        );
        assert_eq!(
            client.request("GET", "/v1/builds", &[]).unwrap().status,
            200
        );
    }

    let (manifest_id, _) = put_manifest(&store, b"rbac-tpl", b"rbac-tpl-idx");
    let manifest_key = format_key(&manifest_id).unwrap();
    let tpl_body = format!("{{\"manifest\":\"{manifest_key}\",\"schema_epoch\":1}}");

    // Api succeeds on control-plane mutations.
    assert_eq!(
        api_client
            .request("POST", "/v1/templates/app", tpl_body.as_bytes())
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        api_client
            .request("POST", "/v1/gc/run", &[])
            .unwrap()
            .status,
        200
    );
    assert_eq!(
        api_client
            .request("POST", "/v1/gc/families/run", &[])
            .unwrap()
            .status,
        200
    );

    // Worker can create a family and register/drop family snapshot leases.
    let fam_resp = worker_client
        .request("POST", "/v1/families", b"{}")
        .unwrap();
    assert_eq!(fam_resp.status, 200);
    let snap_body =
        format!("{{\"snapshot_id\":\"{manifest_key}\",\"pinned\":false,\"ttl_ms\":60000}}");
    assert_eq!(
        worker_client
            .request("POST", "/v1/families/1/snapshots", snap_body.as_bytes())
            .unwrap()
            .status,
        200
    );
    let snap_hex66 = hex_encode(&manifest_id.to_bytes());
    assert_eq!(
        worker_client
            .request(
                "DELETE",
                &format!("/v1/families/1/snapshots/{snap_hex66}"),
                &[]
            )
            .unwrap()
            .status,
        200
    );

    // Worker, Autoscaler, and Scheduler are denied (403 Forbidden) on control-plane mutations.
    let profile_body = format!(
        "{{\"target_blob\":\"{manifest_key}\",\"workload_key\":\"fn:a\",\"tenant_id\":7,\"profile_blob_id\":\"{manifest_key}\",\"ttl_ms\":60000}}"
    );
    let denied_cases: &[(&str, &str, &[u8])] = &[
        ("POST", "/v1/gc/run", b""),
        ("POST", "/v1/gc/families/run", b""),
        ("POST", "/v1/templates/app", tpl_body.as_bytes()),
        ("DELETE", "/v1/templates/app", b""),
        ("POST", "/v1/builds/v1", b"{}"),
        ("POST", "/v1/builds/v1/active", b"{\"active\":true}"),
        ("DELETE", "/v1/builds/v1", b""),
        ("DELETE", "/v1/families/1/base_image", b""),
        ("PUT", "/v1/profiles", profile_body.as_bytes()),
        (
            "DELETE",
            &format!("/v1/profiles?target_blob={snap_hex66}&workload_key=fn%3Aa&tenant_id=7"),
            b"",
        ),
        (
            "POST",
            "/v1/regions/us-west/state",
            b"{\"state\":\"blackout\"}",
        ),
        (
            "POST",
            "/v1/regions/us-west/evacuate",
            b"{\"target_region\":\"us-east\"}",
        ),
    ];
    for client in [&worker_client, &autoscaler_client, &scheduler_client] {
        for &(method, path, body) in denied_cases {
            let resp = client.request(method, path, body).unwrap();
            assert_eq!(
                resp.status,
                403,
                "expected 403 for {method} {path}, got {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            );
            assert!(
                String::from_utf8_lossy(&resp.body).contains("\"error\""),
                "403 response must carry JSON error body"
            );
        }
    }

    // Autoscaler and Scheduler are also denied on family creation.
    for client in [&autoscaler_client, &scheduler_client] {
        assert_eq!(
            client
                .request("POST", "/v1/families", b"{}")
                .unwrap()
                .status,
            403
        );
    }
}
