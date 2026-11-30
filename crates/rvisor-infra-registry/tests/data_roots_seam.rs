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

use rvisor_blob::{BlobId, BlobStore, LocalDirStore, hash_data};
use rvisor_infra_data::{
    CreateOrOpenReq, DataClient, DataServer, DataServerHandle, DataService, DataServiceConfig,
    ListenEndpoint, LocalWalDataLog, ObjectKind, SystemClock as DataClock,
};
use rvisor_infra_registry::{
    CompositeLiveRootSource, DataServiceLiveRootSource, GarbageCollector, GcConfig,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource, ManifestRegistry,
    ManualClock, RegistryError,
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

#[allow(dead_code)]
fn _assert_blob_id_type(_: BlobId) {}
