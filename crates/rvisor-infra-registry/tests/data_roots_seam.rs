#![forbid(unsafe_code)]

//! End-to-end integration tests for [`DataServiceLiveRootSource`] and the
//! `rvisor-infra-registry --data-addr` / `--max-data-roots` CLI flags (issue #463).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rustls_pki_types::ServerName;
use rvisor_blob::{BlobId, BlobStore, LocalDirStore, hash_data};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataServerHandle, DataService, DataServiceConfig,
    ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock as DataClock,
};
use rvisor_infra_registry::{
    CompositeLiveRootSource, DEFAULT_DATA_SVID_SHARD, DEFAULT_DATA_TLS_SERVER_NAME,
    DataServiceLiveRootSource, GarbageCollector, GcConfig, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, LiveRootSource, ManifestRegistry, ManualClock, RegistryError,
    RegistryMtlsClient, build_data_client_tls, parse_server_name,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    PeerPolicy, RotatingSvidStore, SvidId, SvidRole, SvidRoleKind, TwoLoopAuthority,
    build_mtls_client_config, build_mtls_server_config, now_unix_secs,
};

const SPILL_THRESHOLD: usize = 1024;
const BIG_VALUE_LEN: usize = 4096;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "rvisor-reg-data-roots-{tag}-{}-{n}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn join(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn start_data_server(store: Arc<dyn BlobStore>) -> (Arc<DataService>, DataServerHandle, String) {
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: SPILL_THRESHOLD,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            store,
            Arc::new(DataClock::new()),
        )
        .expect("open DataService"),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .expect("bind DataServer")
        .spawn();
    let addr = srv.bound_addr().to_string();
    (svc, srv, addr)
}

fn open_dict(client: &mut DataClient, name: &str) -> u64 {
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "reg-gc", name);
    req.durable_default = true;
    client.create_or_open(&req).unwrap().object_id
}

fn http_post(addr: SocketAddr, path: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let req = format!(
        "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut raw = String::new();
    stream.read_to_string(&mut raw).unwrap();
    let status = raw
        .lines()
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .expect("HTTP status code");
    let body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (status, body)
}

fn wait_addr_file(path: &Path) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(s) = fs::read_to_string(path)
            && let Ok(addr) = s.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        assert!(Instant::now() < deadline, "addr file timed out: {path:?}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn data_service_live_root_source_unions_members_enforces_cap_and_fails_closed() {
    let tmp = TempDir::new("union-cap");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));

    let (_svc1, srv1, addr1) = start_data_server(Arc::clone(&store) as Arc<dyn BlobStore>);
    let (_svc2, srv2, addr2) = start_data_server(Arc::clone(&store) as Arc<dyn BlobStore>);

    let mut c1 = DataClient::connect_str(&addr1).unwrap();
    let mut c2 = DataClient::connect_str(&addr2).unwrap();
    let d1 = open_dict(&mut c1, "m1");
    let d2 = open_dict(&mut c2, "m2");

    let v1 = vec![0x11u8; BIG_VALUE_LEN];
    let v2 = vec![0x22u8; BIG_VALUE_LEN];
    let v_shared = vec![0x33u8; BIG_VALUE_LEN];
    let (id1, id2, id_shared) = (hash_data(&v1), hash_data(&v2), hash_data(&v_shared));

    c1.dict_put(
        d1,
        &[(&b"k1"[..], &v1[..]), (&b"shared"[..], &v_shared[..])],
        true,
    )
    .unwrap();
    c2.dict_put(
        d2,
        &[(&b"k2"[..], &v2[..]), (&b"shared"[..], &v_shared[..])],
        true,
    )
    .unwrap();
    let (orphan, _) = store.put_data(b"unreferenced orphan blob").unwrap();

    // Empty address list fails closed.
    let empty_src = DataServiceLiveRootSource::new(Vec::new(), Duration::from_secs(5));
    assert!(matches!(
        empty_src.live_job_roots(),
        Err(RegistryError::RootSource {
            source: "data_blobs",
            ..
        })
    ));

    // Union deduplicates `id_shared` and includes both members' unique spilled blobs.
    let src = Arc::new(DataServiceLiveRootSource::new(
        vec![addr1.clone(), addr2.clone()],
        Duration::from_secs(5),
    ));
    let roots = src.live_job_roots().unwrap();
    assert_eq!(roots.len(), 3, "expected 3 deduplicated roots: {roots:?}");
    assert!(roots.contains(&id1));
    assert!(roots.contains(&id2));
    assert!(roots.contains(&id_shared));

    // Cap too low fails closed and deletes zero blobs.
    let capped_src = Arc::new(DataServiceLiveRootSource::with_max_total(
        vec![addr1.clone(), addr2.clone()],
        Duration::from_secs(5),
        1,
    ));
    let reg = Arc::new(ManifestRegistry::open_with_clock(tmp.join("reg"), clock.clone()).unwrap());
    let capped_gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        capped_src,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap();
    assert!(matches!(
        capped_gc.run_cycle(),
        Err(RegistryError::RootSource {
            source: "data_blobs",
            ..
        })
    ));
    assert!(
        store.head(&orphan).unwrap().is_some(),
        "fail-closed cap error must delete zero blobs"
    );

    // Raising the cap succeeds: keeps all 3 spilled blobs, sweeps the orphan.
    let composite = Arc::new(CompositeLiveRootSource::new(vec![
        Arc::new(InMemoryLiveRootSource::new()),
        src,
    ]));
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        composite,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap();
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 1);
    assert!(store.head(&orphan).unwrap().is_none());
    assert!(store.head(&id1).unwrap().is_some());
    assert!(store.head(&id2).unwrap().is_some());
    assert!(store.head(&id_shared).unwrap().is_some());

    // Dropping one member makes mark fail closed and protects new orphans from premature deletion.
    drop(c2);
    drop(srv2);
    let (orphan2, _) = store.put_data(b"orphan while member 2 is down").unwrap();
    assert!(matches!(
        gc.run_cycle(),
        Err(RegistryError::RootSource {
            source: "data_blobs",
            ..
        })
    ));
    assert!(store.head(&orphan2).unwrap().is_some());
    assert!(store.head(&id1).unwrap().is_some());
    assert!(store.head(&id2).unwrap().is_some());

    drop(c1);
    drop(srv1);
}

#[test]
fn registry_daemon_data_addr_and_max_data_roots_cli() {
    let tmp = TempDir::new("daemon-cli");
    let blob_dir = tmp.join("blobs");
    let state_dir = tmp.join("state");
    let addr_file = tmp.join("registry.addr");
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());

    let (_svc1, srv1, addr1) = start_data_server(Arc::clone(&store) as Arc<dyn BlobStore>);
    let (_svc2, srv2, addr2) = start_data_server(Arc::clone(&store) as Arc<dyn BlobStore>);

    let mut c1 = DataClient::connect_str(&addr1).unwrap();
    let mut c2 = DataClient::connect_str(&addr2).unwrap();
    let d1 = open_dict(&mut c1, "d1");
    let d2 = open_dict(&mut c2, "d2");

    let v1 = vec![0xA1u8; BIG_VALUE_LEN];
    let v2 = vec![0xB2u8; BIG_VALUE_LEN];
    let (id1, id2) = (hash_data(&v1), hash_data(&v2));
    c1.dict_put(d1, &[(b"k1", &v1)], true).unwrap();
    c2.dict_put(d2, &[(b"k2", &v2)], true).unwrap();
    let (orphan, _) = store.put_data(b"daemon orphan").unwrap();

    // Wait just past the tiny grace window (100 ms) so all 3 blobs are old enough to sweep
    // unless rooted.
    thread::sleep(Duration::from_millis(250));

    let _daemon = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--data-addr",
                &addr1,
                "--data-addr",
                &addr2,
                "--max-data-roots",
                "64",
                "--freshness-ms",
                "10",
                "--max-commit-ms",
                "10",
                "--clock-slack-ms",
                "10",
                "--grace-ms",
                "100",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-registry"),
    ));
    let reg_addr = wait_addr_file(&addr_file);

    let (status, body) = http_post(reg_addr, "/v1/gc/run");
    assert_eq!(status, 200, "unexpected GC response: {body}");
    assert!(store.head(&id1).unwrap().is_some(), "member 1 root kept");
    assert!(store.head(&id2).unwrap().is_some(), "member 2 root kept");
    assert!(
        store.head(&orphan).unwrap().is_none(),
        "unreferenced orphan swept"
    );

    // Delete key on member 1; after grace, a second GC run sweeps `id1` while keeping `id2`.
    c1.dict_delete(d1, &[b"k1"], true).unwrap();
    let (status2, body2) = http_post(reg_addr, "/v1/gc/run");
    assert_eq!(status2, 200, "unexpected GC response 2: {body2}");
    assert!(
        store.head(&id1).unwrap().is_none(),
        "deleted member 1 blob swept"
    );
    assert!(store.head(&id2).unwrap().is_some(), "member 2 root kept");

    drop(c1);
    drop(c2);
    drop(srv1);
    drop(srv2);
}

fn encode_pem(label: &str, der: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut b64 = String::with_capacity(der.len().div_ceil(3) * 4);
    for chunk in der.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        b64.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        b64.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        if chunk.len() > 1 {
            b64.push(TABLE[((triple >> 6) & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
        if chunk.len() > 2 {
            b64.push(TABLE[(triple & 0x3f) as usize] as char);
        } else {
            b64.push('=');
        }
    }
    let mut out = format!("-----BEGIN {label}-----\n");
    for line in b64.as_bytes().chunks(64) {
        out.push_str(std::str::from_utf8(line).expect("ascii b64"));
        out.push('\n');
    }
    out.push_str(&format!("-----END {label}-----\n"));
    out
}

fn write_svid_pems(
    dir: &Path,
    prefix: &str,
    leaf: &LeafSvid,
    bundle_ders: &[Vec<u8>],
) -> (PathBuf, PathBuf, PathBuf) {
    let cert_path = dir.join(format!("{prefix}.crt.pem"));
    let key_path = dir.join(format!("{prefix}.key.pem"));
    let bundle_path = dir.join(format!("{prefix}.bundle.pem"));

    let mut cert_pem = String::new();
    for cert in &leaf.cert_chain_der {
        cert_pem.push_str(&encode_pem("CERTIFICATE", cert.as_ref()));
    }
    fs::write(&cert_path, cert_pem).expect("write cert pem");
    fs::write(
        &key_path,
        encode_pem("PRIVATE KEY", &leaf.private_key_pkcs8_der),
    )
    .expect("write key pem");

    let mut bundle_pem = String::new();
    for anchor in bundle_ders {
        bundle_pem.push_str(&encode_pem("CERTIFICATE", anchor));
    }
    fs::write(&bundle_path, bundle_pem).expect("write bundle pem");
    (cert_path, key_path, bundle_path)
}

fn start_mtls_data_server(
    store: Arc<dyn BlobStore>,
    server_leaf: &LeafSvid,
    trust_bundle: rvisor_infra_svid::TrustBundleStore,
    trust_domain: &str,
    region: &str,
) -> (Arc<DataService>, DataServerHandle, SocketAddr) {
    let resolver = Arc::new(RotatingSvidStore::new(server_leaf).expect("server resolver"));
    let server_policy = PeerPolicy::roles_in_region(
        trust_domain,
        region,
        [SvidRoleKind::Api, SvidRoleKind::Worker, SvidRoleKind::Log],
    );
    let tls_cfg = build_mtls_server_config(resolver, trust_bundle, server_policy)
        .expect("build data server mTLS config");
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: SPILL_THRESHOLD,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            store,
            Arc::new(DataClock::new()),
        )
        .expect("open DataService"),
    );
    let srv = DataServer::bind_tcp_tls("127.0.0.1:0", Arc::clone(&svc), tls_cfg)
        .expect("bind mTLS DataServer")
        .spawn();
    let addr = match srv.bound_addr() {
        rvisor_infra_data::BoundAddress::Tcp(sa) => *sa,
        other => panic!("expected TCP bound address, got {other:?}"),
    };
    (svc, srv, addr)
}

#[test]
fn data_service_live_root_source_mtls_enforces_shard_and_preserves_spilled_blobs() {
    let trust_domain = "rvisor.test";
    let region = "us-east-1";
    let now = now_unix_secs();

    let auth = TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle_store = auth.trust_bundle_store();

    let reg_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Api {
                    region: region.into(),
                    id: "registry-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue registry leaf");
    let reg_resolver = Arc::new(RotatingSvidStore::new(&reg_leaf).expect("registry resolver"));

    // Fail-closed parameter validation on build_data_client_tls.
    assert!(
        build_data_client_tls(
            Arc::clone(&reg_resolver),
            bundle_store.clone(),
            "",
            region,
            DEFAULT_DATA_SVID_SHARD,
        )
        .is_err()
    );
    assert!(
        build_data_client_tls(
            Arc::clone(&reg_resolver),
            bundle_store.clone(),
            trust_domain,
            "",
            DEFAULT_DATA_SVID_SHARD,
        )
        .is_err()
    );
    assert!(
        build_data_client_tls(
            Arc::clone(&reg_resolver),
            bundle_store.clone(),
            trust_domain,
            region,
            "",
        )
        .is_err()
    );

    let data_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Log {
                    region: region.into(),
                    shard: DEFAULT_DATA_SVID_SHARD.into(),
                    node: "data-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue data leaf");
    let wrong_shard_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Log {
                    region: region.into(),
                    shard: "not-data".into(),
                    node: "log-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue wrong-shard leaf");
    let wrong_region_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Log {
                    region: "eu-west-1".into(),
                    shard: DEFAULT_DATA_SVID_SHARD.into(),
                    node: "data-eu-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue wrong-region leaf");

    let tmp = TempDir::new("mtls-roots");
    let store = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let (_svc_ok, srv_ok, addr_ok) = start_mtls_data_server(
        Arc::clone(&store) as Arc<dyn BlobStore>,
        &data_leaf,
        bundle_store.clone(),
        trust_domain,
        region,
    );
    let (_svc_wrong_shard, srv_wrong_shard, addr_wrong_shard) = start_mtls_data_server(
        Arc::clone(&store) as Arc<dyn BlobStore>,
        &wrong_shard_leaf,
        bundle_store.clone(),
        trust_domain,
        region,
    );
    let (_svc_wrong_region, srv_wrong_region, addr_wrong_region) = start_mtls_data_server(
        Arc::clone(&store) as Arc<dyn BlobStore>,
        &wrong_region_leaf,
        bundle_store.clone(),
        trust_domain,
        "eu-west-1",
    );

    let data_client_tls = build_data_client_tls(
        Arc::clone(&reg_resolver),
        bundle_store.clone(),
        trust_domain,
        region,
        DEFAULT_DATA_SVID_SHARD,
    )
    .expect("build data client mTLS config");
    let sni = parse_server_name(DEFAULT_DATA_TLS_SERVER_NAME).unwrap();

    // Seed a spilled blob over mTLS and an unreferenced orphan directly in the store.
    let mut data_client =
        DataClient::connect_tcp_tls(addr_ok, Arc::clone(&data_client_tls), sni.clone())
            .expect("connect mTLS data client");
    let dict_id = open_dict(&mut data_client, "mtls-dict");
    let spilled_val = vec![0xD7u8; BIG_VALUE_LEN];
    let spilled_id = hash_data(&spilled_val);
    data_client
        .dict_put(dict_id, &[(b"k-mtls", &spilled_val)], true)
        .expect("put spilled value over mTLS");
    let (orphan_id, _) = store.put_data(b"mtls orphan blob").unwrap();

    // Legitimate mTLS DataServiceLiveRootSource preserves spilled blob and sweeps orphan.
    let src_ok = Arc::new(
        DataServiceLiveRootSource::new(vec![addr_ok.to_string()], Duration::from_secs(5))
            .with_tls_config(sni.clone(), Arc::clone(&data_client_tls)),
    );
    assert!(src_ok.is_tls());
    assert_eq!(src_ok.live_job_roots().unwrap(), vec![spilled_id]);

    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));
    let reg = Arc::new(
        ManifestRegistry::open_with_clock(tmp.join("state"), Arc::clone(&clock) as Arc<_>).unwrap(),
    );
    let gc = GarbageCollector::new(
        GcConfig::default(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        src_ok,
        Arc::new(InMemoryVolumeRootSource::new()),
        Arc::clone(&clock) as Arc<_>,
    )
    .unwrap();
    let report = gc.run_cycle().unwrap();
    assert!(report.deleted_bytes >= 1);
    assert!(
        store.head(&spilled_id).unwrap().is_some(),
        "spilled blob rooted over mTLS must survive GC"
    );
    assert!(
        store.head(&orphan_id).unwrap().is_none(),
        "unreferenced orphan must be swept"
    );

    // Wrong-shard Log SVID server must be rejected fail-closed and delete zero blobs.
    let (orphan2, _) = store.put_data(b"fail-closed orphan").unwrap();
    let src_wrong_shard = Arc::new(
        DataServiceLiveRootSource::new(vec![addr_wrong_shard.to_string()], Duration::from_secs(5))
            .with_tls_config(sni.clone(), Arc::clone(&data_client_tls)),
    );
    let gc_wrong_shard = GarbageCollector::new(
        GcConfig::default(),
        Arc::clone(&reg),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        src_wrong_shard,
        Arc::new(InMemoryVolumeRootSource::new()),
        Arc::clone(&clock) as Arc<_>,
    )
    .unwrap();
    let err = gc_wrong_shard
        .run_cycle()
        .expect_err("wrong-shard data server must fail closed");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "data_blobs",
                ..
            }
        ),
        "unexpected error: {err:?}"
    );
    assert!(
        store.head(&orphan2).unwrap().is_some(),
        "fail-closed mTLS error must delete zero blobs"
    );

    // Wrong-region Data SVID server must also be rejected fail-closed.
    let src_wrong_region =
        DataServiceLiveRootSource::new(vec![addr_wrong_region.to_string()], Duration::from_secs(5))
            .with_tls_config(sni.clone(), Arc::clone(&data_client_tls));
    let err = src_wrong_region
        .live_job_roots()
        .expect_err("wrong-region data server must fail closed");
    assert!(matches!(
        err,
        RegistryError::RootSource {
            source: "data_blobs",
            ..
        }
    ));

    // unix:// data endpoint under TLS fails closed.
    let src_unix = DataServiceLiveRootSource::new(
        vec!["unix:///tmp/nonexistent-data.sock".into()],
        Duration::from_secs(5),
    )
    .with_tls_config(sni, data_client_tls);
    let err = src_unix
        .live_job_roots()
        .expect_err("unix:// under TLS must fail closed");
    assert!(err.to_string().contains("unix://"), "err={err}");

    drop(data_client);
    drop(srv_ok);
    drop(srv_wrong_shard);
    drop(srv_wrong_region);
}

#[test]
fn registry_daemon_data_addr_mtls_cli_end_to_end() {
    let trust_domain = "rvisor.test";
    let region = "us-east-1";
    let custom_shard = "data-shard-7";
    let custom_sni = "data.custom.internal";
    let now = now_unix_secs();

    let auth = TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap authority");
    let bundle_store = auth.trust_bundle_store();
    let bundle_ders: Vec<Vec<u8>> = bundle_store
        .current()
        .anchors()
        .iter()
        .map(|a| a.raw_der.clone())
        .collect();

    let reg_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Api {
                    region: region.into(),
                    id: "registry-cli".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue registry leaf");
    let data_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Log {
                    region: region.into(),
                    shard: custom_shard.into(),
                    node: "data-cli-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue data leaf");
    let worker_leaf = auth
        .issue_leaf(
            &SvidId::from_role(
                trust_domain,
                &SvidRole::Worker {
                    region: region.into(),
                    id: "worker-1".into(),
                },
            )
            .unwrap(),
            now,
            DEFAULT_LEAF_TTL_SECS,
        )
        .expect("issue worker leaf");

    let tmp = TempDir::new("daemon-data-mtls");
    let blob_dir = tmp.join("blobs");
    let state_dir = tmp.join("state");
    let addr_file = tmp.join("registry.addr");
    let pem_dir = tmp.join("pems");
    fs::create_dir_all(&pem_dir).unwrap();
    let (reg_cert, reg_key, reg_bundle) =
        write_svid_pems(&pem_dir, "registry", &reg_leaf, &bundle_ders);

    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let (_svc, srv, data_addr) = start_mtls_data_server(
        Arc::clone(&store) as Arc<dyn BlobStore>,
        &data_leaf,
        bundle_store.clone(),
        trust_domain,
        region,
    );

    // Seed spilled blob on the mTLS DataServer.
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).unwrap());
    let data_client_tls = build_data_client_tls(
        Arc::clone(&worker_resolver),
        bundle_store.clone(),
        trust_domain,
        region,
        custom_shard,
    )
    .unwrap();
    let mut dc = DataClient::connect_tcp_tls(
        data_addr,
        data_client_tls,
        ServerName::try_from(custom_sni).unwrap(),
    )
    .expect("connect mTLS data client");
    let dict_id = open_dict(&mut dc, "cli-mtls-dict");
    let v_spilled = vec![0xE5u8; BIG_VALUE_LEN];
    let spilled_id = hash_data(&v_spilled);
    dc.dict_put(dict_id, &[(b"k-cli", &v_spilled)], true)
        .expect("put spilled value");
    let (orphan_id, _) = store.put_data(b"cli mtls orphan").unwrap();

    // Wait past tiny grace period (100 ms).
    thread::sleep(Duration::from_millis(250));

    // Verify CLI rejects --tls-* + unix:// --data-addr fail-closed.
    let bad_out = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .args([
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--data-addr",
            "unix:///tmp/not-allowed.sock",
            "--tls-cert",
            reg_cert.to_str().unwrap(),
            "--tls-key",
            reg_key.to_str().unwrap(),
            "--tls-trust-bundle",
            reg_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            trust_domain,
            "--tls-region",
            region,
        ])
        .output()
        .expect("run bad CLI args");
    assert!(
        !bad_out.status.success(),
        "unix --data-addr with --tls-* must fail closed"
    );

    // Spawn real mTLS rvisor-infra-registry wired to the mTLS DataServer with custom shard & SNI.
    let _daemon = ChildGuard(Some(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--blob-dir",
                blob_dir.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--data-addr",
                &data_addr.to_string(),
                "--max-data-roots",
                "64",
                "--freshness-ms",
                "10",
                "--max-commit-ms",
                "10",
                "--clock-slack-ms",
                "10",
                "--grace-ms",
                "100",
                "--tls-cert",
                reg_cert.to_str().unwrap(),
                "--tls-key",
                reg_key.to_str().unwrap(),
                "--tls-trust-bundle",
                reg_bundle.to_str().unwrap(),
                "--tls-trust-domain",
                trust_domain,
                "--tls-region",
                region,
                "--tls-data-shard",
                custom_shard,
                "--tls-data-server-name",
                custom_sni,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn mTLS rvisor-infra-registry"),
    ));
    let reg_addr = wait_addr_file(&addr_file);

    // Worker SVID is forbidden from triggering GC (RBAC), while an Api SVID succeeds.
    let worker_http_tls = build_mtls_client_config(
        worker_resolver,
        bundle_store.clone(),
        PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Api]),
    )
    .expect("build worker registry HTTP mTLS client config");
    let worker_http_client = RegistryMtlsClient::new(
        reg_addr,
        ServerName::try_from("registry.rvisor.internal").unwrap(),
        worker_http_tls,
        Duration::from_secs(10),
    )
    .expect("create worker RegistryMtlsClient");
    let denied = worker_http_client
        .request("POST", "/v1/gc/run", &[])
        .expect("worker POST /v1/gc/run over mTLS");
    assert_eq!(
        denied.status, 403,
        "worker role must be denied POST /v1/gc/run"
    );

    // Trigger GC over mTLS 1.3 as an authorized Api SVID.
    let api_resolver = Arc::new(RotatingSvidStore::new(&reg_leaf).unwrap());
    let http_client_tls = build_mtls_client_config(
        api_resolver,
        bundle_store,
        PeerPolicy::roles_in_region(trust_domain, region, [SvidRoleKind::Api]),
    )
    .expect("build registry HTTP mTLS client config");
    let http_client = RegistryMtlsClient::new(
        reg_addr,
        ServerName::try_from("registry.rvisor.internal").unwrap(),
        http_client_tls,
        Duration::from_secs(10),
    )
    .expect("create RegistryMtlsClient");

    let resp1 = http_client
        .request("POST", "/v1/gc/run", &[])
        .expect("POST /v1/gc/run over mTLS");
    assert_eq!(
        resp1.status, 200,
        "unexpected GC response: {:?}",
        resp1.body
    );
    assert!(
        store.head(&spilled_id).unwrap().is_some(),
        "spilled data blob must survive mTLS GC"
    );
    assert!(
        store.head(&orphan_id).unwrap().is_none(),
        "orphan blob must be swept"
    );

    // Delete the spilled key on DataServer and re-run GC -> spilled blob is now swept.
    dc.dict_delete(dict_id, &[b"k-cli"], true)
        .expect("delete spilled key");
    let resp2 = http_client
        .request("POST", "/v1/gc/run", &[])
        .expect("second POST /v1/gc/run over mTLS");
    assert_eq!(
        resp2.status, 200,
        "unexpected second GC response: {:?}",
        resp2.body
    );
    assert!(
        store.head(&spilled_id).unwrap().is_none(),
        "deleted spilled blob must be swept on second GC"
    );

    drop(dc);
    drop(srv);
}

#[allow(dead_code)]
fn _assert_blob_id_type(_: BlobId) {}
