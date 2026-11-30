#![forbid(unsafe_code)]

//! Spilled data-service blobs as `rvisor-infra-registry` GC roots: a real `GarbageCollector`
//! sweeps a `LocalDirStore` the data service spills into, and learns the data service's roots
//! through `BlobRoots` (`0x000A`).
//!
//! Two `LocalDirStore` instances on one directory are not safe while a sweep runs concurrently
//! with a put of the same id (issue 484: the conditional delete is not atomic against another
//! instance's rename). These tests are safe because no put of an id runs while a sweep may delete
//! it: every sweep here runs between client calls, and the mid-spill sweep runs after the rename,
//! on the same store instance the data service writes through.

use std::collections::HashMap;
use std::fs;
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, LocalDirStore, MemoryStore, hash_data,
};
use rvisor_infra_data::proto::{read_raw_frame, write_frame};
use rvisor_infra_data::{
    BinWriter, CreateOrOpenReq, DEFAULT_MAX_BLOB_ROOTS_TOTAL, DataClient, DataError,
    DataRaftStateMachine, DataServer, DataServerHandle, DataService, DataServiceConfig,
    FrameHeader, ListenEndpoint, LocalWalDataLog, ObjectKind, Opcode, RaftDataLog, StatusCode,
    SystemClock,
};
use rvisor_infra_log::raft::{
    BoundRaftNode, ClusterConfig, NodeId, RaftConfig, RaftNode, ReplicatedLog, WalDurability,
};
use rvisor_infra_registry::{
    CompositeLiveRootSource, GarbageCollector, GcConfig, GcReport, InMemoryLiveRootSource,
    InMemoryVolumeRootSource, LiveRootSource, ManifestRegistry, ManualClock, RegistryError,
};

const BIG: usize = 128 * 1024;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("rvisor-data-gc-{tag}-{}-{n}", std::process::id()));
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

struct DataProcess {
    child: Option<Child>,
    addr: String,
}

impl DataProcess {
    fn spawn(state_dir: &Path, blob_dir: &Path, addr_file: &Path) -> Self {
        let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-data"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(state_dir)
            .arg("--blob-dir")
            .arg(blob_dir)
            .arg("--addr-file")
            .arg(addr_file)
            .args(["--durability", "buffered"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn rvisor-infra-data");
        let mut proc = Self {
            child: Some(child),
            addr: String::new(),
        };
        let deadline = Instant::now() + Duration::from_secs(120);
        loop {
            if let Ok(s) = fs::read_to_string(addr_file)
                && !s.trim().is_empty()
            {
                proc.addr = s.trim().to_owned();
                return proc;
            }
            let exited = proc.child.as_mut().unwrap().try_wait().unwrap();
            assert!(exited.is_none(), "rvisor-infra-data exited: {exited:?}");
            assert!(
                Instant::now() < deadline,
                "rvisor-infra-data never wrote its address"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill(&mut self) {
        if let Some(mut c) = self.child.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

impl Drop for DataProcess {
    fn drop(&mut self) {
        self.kill();
    }
}

/// What the registry would run: every listed data-service member's `BlobRoots`, fail closed.
struct DataServiceRoots {
    addrs: Vec<String>,
}

impl LiveRootSource for DataServiceRoots {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let mut out = Vec::new();
        for addr in &self.addrs {
            let roots = DataClient::connect_str(addr)
                .and_then(|mut c| {
                    let t = Some(Duration::from_secs(30));
                    c.set_timeouts(t, t)?;
                    c.blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL)
                })
                .map_err(|e| RegistryError::RootSource {
                    source: "data_blobs",
                    message: format!("BlobRoots from data service {addr}: {e}"),
                })?;
            out.extend(roots);
        }
        Ok(out)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn collector(
    registry_dir: &Path,
    store: Arc<dyn BlobStore>,
    data_addrs: Vec<String>,
    clock: Arc<ManualClock>,
) -> GarbageCollector {
    let jobs: Arc<dyn LiveRootSource> = Arc::new(InMemoryLiveRootSource::new());
    let data: Arc<dyn LiveRootSource> = Arc::new(DataServiceRoots { addrs: data_addrs });
    let registry =
        Arc::new(ManifestRegistry::open_with_clock(registry_dir, clock.clone()).unwrap());
    GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        registry,
        store,
        Arc::new(CompositeLiveRootSource::new(vec![jobs, data])),
        Arc::new(InMemoryVolumeRootSource::new()),
        clock,
    )
    .unwrap()
}

fn big(fill: u8) -> Vec<u8> {
    vec![fill; BIG]
}

fn durable_dict(c: &mut DataClient, name: &str) -> u64 {
    let mut req = CreateOrOpenReq::named(ObjectKind::Dict, "gc", name);
    req.durable_default = true;
    c.create_or_open(&req).unwrap().object_id
}

fn get(c: &mut DataClient, dict: u64, key: &[u8], stale_ok: bool) -> Option<Vec<u8>> {
    c.dict_get(dict, &[key], stale_ok).unwrap()[0]
        .as_ref()
        .map(|i| i.value.clone())
}

fn present(store: &LocalDirStore, id: &BlobId) -> bool {
    store.head(id).unwrap().is_some()
}

#[test]
fn spilled_dict_value_survives_registry_sweeps_until_dropped_and_unreachable_service_fails_closed()
{
    let tmp = TempDir::new("sweep");
    let blob_dir = tmp.join("blobs");
    let state_dir = tmp.join("state");
    let store = Arc::new(LocalDirStore::open(&blob_dir).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));

    let mut data = DataProcess::spawn(&state_dir, &blob_dir, &tmp.join("data-1.addr"));
    let mut c = DataClient::connect_str(&data.addr).unwrap();
    let dict = durable_dict(&mut c, "d");
    let (v1, v2, v3) = (big(1), big(2), big(3));
    let (x1, x2, x3) = (hash_data(&v1), hash_data(&v2), hash_data(&v3));

    c.dict_put(dict, &[(b"a", &v1)], true).unwrap();
    let (orphan, _) = store.put_data(b"not referenced by anything").unwrap();
    assert!(
        present(&store, &x1),
        "128 KiB value spilled to the shared store"
    );

    let gc = collector(
        &tmp.join("registry-1"),
        store.clone(),
        vec![data.addr.clone()],
        clock.clone(),
    );
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 1, "{report:?}");
    assert!(present(&store, &x1));
    assert!(!present(&store, &orphan));
    assert_eq!(get(&mut c, dict, b"a", false), Some(v1));

    c.dict_put(dict, &[(b"a", &v2)], true).unwrap();
    c.dict_put(dict, &[(b"b", &v3)], true).unwrap();
    c.dict_delete(dict, &[b"b"], true).unwrap();
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 2, "{report:?}");
    assert!(!present(&store, &x1), "overwritten value's blob collected");
    assert!(!present(&store, &x3), "deleted value's blob collected");
    assert!(present(&store, &x2));
    assert_eq!(get(&mut c, dict, b"a", false), Some(v2.clone()));

    drop(c);
    data.kill();
    let (orphan2, _) = store.put_data(b"would be collectable").unwrap();
    let err = gc.run_cycle().unwrap_err();
    assert!(
        matches!(err, RegistryError::RootSource { .. }),
        "expected fail-closed RootSource error, got {err:?}"
    );
    assert!(present(&store, &x2));
    assert!(
        present(&store, &orphan2),
        "nothing deleted while the data service is down"
    );

    let data = DataProcess::spawn(&state_dir, &blob_dir, &tmp.join("data-2.addr"));
    let gc = collector(
        &tmp.join("registry-2"),
        store.clone(),
        vec![data.addr.clone()],
        clock,
    );
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 1, "{report:?}");
    assert!(!present(&store, &orphan2));
    assert!(
        present(&store, &x2),
        "WAL-replayed reference is still a root"
    );
    let mut c = DataClient::connect_str(&data.addr).unwrap();
    assert_eq!(get(&mut c, dict, b"a", false), Some(v2));
}

fn in_process(
    store: Arc<dyn BlobStore>,
    spill_threshold: usize,
) -> (Arc<DataService>, DataServerHandle) {
    let svc = Arc::new(
        DataService::open(
            DataServiceConfig {
                blob_spill_threshold: spill_threshold,
                ..DataServiceConfig::default()
            },
            Arc::new(LocalWalDataLog::in_memory()),
            store,
            Arc::new(SystemClock::new()),
        )
        .unwrap(),
    );
    let srv = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::clone(&svc))
        .unwrap()
        .spawn();
    (svc, srv)
}

#[test]
fn blob_roots_pages_cover_the_live_set_in_order() {
    let (svc, srv) = in_process(Arc::new(MemoryStore::new()), 1024);
    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let dict = durable_dict(&mut c, "paged");
    for i in 0..7u8 {
        c.dict_put(dict, &[([i], vec![i; 2048])], false).unwrap();
    }
    c.dict_put(dict, &[(b"small", b"inline")], false).unwrap();

    let mut want = svc.live_blob_roots();
    want.sort_unstable();
    assert_eq!(want.len(), 7);

    let mut paged = Vec::new();
    let mut after = BlobId::ZERO;
    let mut pages = 0;
    loop {
        let (ids, done) = c.blob_roots_page(after, 3).unwrap();
        pages += 1;
        assert!(ids.len() <= 3);
        assert!(ids.iter().all(|id| *id > after));
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        paged.extend_from_slice(&ids);
        if done {
            break;
        }
        after = *ids.last().unwrap();
    }
    assert_eq!(pages, 3);
    assert_eq!(paged, want);
    assert_eq!(c.blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL).unwrap(), want);
    assert_eq!(
        c.blob_roots_page(BlobId::ZERO, 0).unwrap(),
        (want.clone(), true)
    );
    assert_eq!(c.blob_roots_page(want[6], 0).unwrap(), (vec![], true));
}

type PutHook = Box<dyn FnOnce(&BlobId) + Send>;

/// Runs `hook` once, inside the first `put`, after the blob is written and before `put` returns.
struct HookStore {
    inner: Arc<LocalDirStore>,
    hook: Mutex<Option<PutHook>>,
}

impl BlobStore for HookStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        let meta = self.inner.put(id, data)?;
        let hook = self.hook.lock().unwrap().take();
        if let Some(hook) = hook {
            hook(id);
        }
        Ok(meta)
    }
    fn get(&self, id: &BlobId) -> Result<Vec<u8>, BlobError> {
        self.inner.get(id)
    }
    fn get_range(&self, id: &BlobId, offset: u64, len: usize) -> Result<Vec<u8>, BlobError> {
        self.inner.get_range(id, offset, len)
    }
    fn head(&self, id: &BlobId) -> Result<Option<BlobMeta>, BlobError> {
        self.inner.head(id)
    }
    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }
    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        self.inner.list(class)
    }
}

#[test]
fn sweep_between_spill_and_reference_keeps_the_new_blob() {
    let tmp = TempDir::new("race");
    let disk = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms()));
    let hooked = Arc::new(HookStore {
        inner: Arc::clone(&disk),
        hook: Mutex::new(None),
    });
    let (_svc, srv) = in_process(hooked.clone(), 64 * 1024);
    let addr = srv.bound_addr().to_string();
    let gc = Arc::new(collector(
        &tmp.join("registry"),
        disk.clone(),
        vec![addr.clone()],
        clock.clone(),
    ));

    let mut c = DataClient::connect(srv.bound_addr()).unwrap();
    let dict = durable_dict(&mut c, "race");
    let value = big(7);
    let x = hash_data(&value);

    let seen = Arc::new(Mutex::new(None::<(GcReport, Vec<BlobId>)>));
    {
        let (gc, seen, disk) = (Arc::clone(&gc), Arc::clone(&seen), Arc::clone(&disk));
        *hooked.hook.lock().unwrap() = Some(Box::new(move |id: &BlobId| {
            let roots = DataClient::connect_str(&addr)
                .unwrap()
                .blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL)
                .unwrap();
            let report = gc.run_cycle().unwrap();
            assert!(
                disk.head(id).unwrap().is_some(),
                "sweep deleted a blob mid-spill"
            );
            *seen.lock().unwrap() = Some((report, roots));
        }));
    }
    c.dict_put(dict, &[(b"k", &value)], true).unwrap();

    let (report, roots_mid_spill) = seen.lock().unwrap().take().expect("hook ran");
    assert!(!roots_mid_spill.contains(&x), "the blob was not yet a root");
    assert_eq!(report.deleted_count, 0, "{report:?}");
    assert!(report.skipped_fresh_count >= 1, "{report:?}");
    assert!(present(&disk, &x));
    assert_eq!(get(&mut c, dict, b"k", false), Some(value));

    clock.advance(10_000_000);
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 0, "{report:?}");
    assert!(present(&disk, &x), "referenced once the put applied");
}

struct Member {
    raft: Arc<RaftNode<DataRaftStateMachine>>,
    server: Option<DataServerHandle>,
    addr: String,
}

impl Drop for Member {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
        self.raft.shutdown();
    }
}

fn raft_group(store: Arc<dyn BlobStore>) -> Vec<Member> {
    let ids: [NodeId; 3] = [1, 2, 3];
    let bounds: Vec<BoundRaftNode<DataRaftStateMachine>> = ids
        .iter()
        .map(|_| BoundRaftNode::bind_ephemeral().unwrap())
        .collect();
    let addrs: Vec<(NodeId, SocketAddr)> =
        ids.iter().zip(&bounds).map(|(&i, b)| (i, b.addr)).collect();
    let cluster = ClusterConfig::voters_only(addrs);
    let mut members = Vec::new();
    let mut peers = HashMap::new();
    for (id, b) in ids.into_iter().zip(bounds) {
        let mut cfg = RaftConfig::new(id, cluster.clone(), WalDurability::InMemory, None);
        cfg.heartbeat_interval_ms = 25;
        cfg.election_timeout_min_ms = 100;
        cfg.election_timeout_max_ms = 200;
        cfg.check_quorum_timeout_ms = 5_000;
        let raft =
            Arc::new(RaftNode::spawn(cfg, DataRaftStateMachine::new("r", 1), Some(b)).unwrap());
        let log = Arc::new(RaftDataLog::from_node(Arc::clone(&raft)));
        let svc = DataService::with_raft_log(
            DataServiceConfig {
                region_name: "r".into(),
                ..DataServiceConfig::default()
            },
            Arc::clone(&log),
            Arc::clone(&store),
            Arc::new(SystemClock::new()),
        )
        .unwrap();
        let server = DataServer::bind(ListenEndpoint::Tcp("127.0.0.1:0".into()), Arc::new(svc))
            .unwrap()
            .spawn();
        let addr = server.bound_addr().to_string();
        peers.insert(id, (log, addr.clone()));
        members.push(Member {
            raft,
            server: Some(server),
            addr,
        });
    }
    for (log, _) in peers.values() {
        for (&id, (_, addr)) in &peers {
            log.set_peer_addr(id, addr.clone());
        }
    }
    members
}

fn wait_for_leader(members: &[Member]) -> usize {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        if let Some(i) = members
            .iter()
            .position(|m| m.raft.is_leader() && m.raft.read_index().is_ok())
        {
            return i;
        }
        assert!(Instant::now() < deadline, "no Raft leader elected");
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_applied(members: &[Member], index: u64) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !members.iter().all(|m| m.raft.applied_index() >= index) {
        assert!(
            Instant::now() < deadline,
            "members never applied index {index}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn raft_every_member_answers_and_a_lagging_member_keeps_its_blobs() {
    let tmp = TempDir::new("raft");
    let disk = Arc::new(LocalDirStore::open(tmp.join("blobs")).unwrap());
    let clock = Arc::new(ManualClock::new(now_ms() + 10_000_000));
    let mut members = raft_group(disk.clone());
    let leader = wait_for_leader(&members);
    let follower = (leader + 1) % 3;
    let gc = collector(
        &tmp.join("registry"),
        disk.clone(),
        members.iter().map(|m| m.addr.clone()).collect(),
        clock,
    );

    let mut lc = DataClient::connect_str(&members[leader].addr).unwrap();
    let mut fc = DataClient::connect_str(&members[follower].addr).unwrap();
    let dict = durable_dict(&mut lc, "raft");
    let (v1, v2) = (big(1), big(2));
    let (x1, x2) = (hash_data(&v1), hash_data(&v2));

    lc.dict_put(dict, &[(b"a", &v1)], false).unwrap();
    wait_applied(&members, members[leader].raft.applied_index());
    assert_eq!(get(&mut fc, dict, b"a", true), Some(v1.clone()));
    assert!(
        fc.blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL)
            .unwrap()
            .contains(&x1),
        "a follower answers BlobRoots"
    );

    lc.dict_put(dict, &[(b"a", &v2)], false).unwrap();
    assert_eq!(
        lc.blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL).unwrap(),
        vec![x2]
    );
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 0, "{report:?}");
    assert!(
        present(&disk, &x1),
        "blob of the follower's stale state kept"
    );
    assert!(present(&disk, &x2));

    wait_applied(&members, members[leader].raft.applied_index());
    assert_eq!(get(&mut fc, dict, b"a", true), Some(v2));
    let report = gc.run_cycle().unwrap();
    assert_eq!(report.deleted_count, 1, "{report:?}");
    assert!(
        !present(&disk, &x1),
        "collected once no member references it"
    );
    assert!(present(&disk, &x2));

    let (orphan, _) = disk.put_data(b"orphan").unwrap();
    let down = (leader + 2) % 3;
    if let Some(s) = members[down].server.take() {
        s.shutdown();
    }
    let err = gc.run_cycle().unwrap_err();
    assert!(matches!(err, RegistryError::RootSource { .. }), "{err:?}");
    assert!(
        present(&disk, &orphan),
        "nothing deleted while a member is unreachable"
    );
}

fn page(done: bool, ids: &[BlobId]) -> Vec<u8> {
    let mut w = BinWriter::new();
    w.write_u8(u8::from(done));
    w.write_u32(ids.len() as u32);
    for id in ids {
        w.write_raw(&id.to_bytes());
    }
    w.into_vec()
}

const FAKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Answers every request on one connection with the next of `pages` (repeating the last).
fn fake_member(pages: Vec<Vec<u8>>) -> (String, thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let join = thread::spawn(move || {
        let deadline = Instant::now() + FAKE_TIMEOUT;
        let mut conn = loop {
            match listener.accept() {
                Ok((conn, _)) => break conn,
                Err(_) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
                Err(e) => panic!("fake member never accepted: {e}"),
            }
        };
        conn.set_nonblocking(false).unwrap();
        conn.set_read_timeout(Some(FAKE_TIMEOUT)).unwrap();
        conn.set_write_timeout(Some(FAKE_TIMEOUT)).unwrap();
        let mut buf = Vec::new();
        for i in 0.. {
            let Ok(Some(req)) = read_raw_frame(&mut conn, &mut buf) else {
                return;
            };
            let body = &pages[i.min(pages.len() - 1)];
            let hdr = FrameHeader::response(
                Opcode::BlobRoots,
                StatusCode::Ok,
                req.stream_id,
                body.len() as u32,
            );
            if write_frame(&mut conn, &hdr, body).is_err() {
                return;
            }
        }
    });
    (addr, join)
}

fn with_fake<T>(pages: Vec<Vec<u8>>, f: impl FnOnce(&mut DataClient) -> T) -> T {
    let (addr, join) = fake_member(pages);
    let mut client = DataClient::connect_str(&addr).unwrap();
    client
        .set_timeouts(Some(FAKE_TIMEOUT), Some(FAKE_TIMEOUT))
        .unwrap();
    let out = f(&mut client);
    drop(client);
    join.join().unwrap();
    out
}

fn is_invalid_frame<T: std::fmt::Debug>(r: Result<T, DataError>) -> bool {
    matches!(r, Err(DataError::InvalidFrame(_)))
}

#[test]
fn blob_roots_walk_rejects_pages_out_of_order_and_terminates() {
    let ids: Vec<BlobId> = (1..=3u8).map(|i| hash_data(&[i])).collect();
    let mut sorted = ids.clone();
    sorted.sort_unstable();
    let (a, b, c) = (sorted[0], sorted[1], sorted[2]);

    for pages in [
        vec![page(true, &[b, a])],
        vec![page(true, &[a, a])],
        vec![page(false, &[a, b]), page(true, &[b, c])],
        vec![page(false, &[a, b])],
    ] {
        let r = with_fake(pages, |c| c.blob_roots(DEFAULT_MAX_BLOB_ROOTS_TOTAL));
        assert!(is_invalid_frame(r));
    }

    let r = with_fake(vec![page(true, &[a, b, c])], |c| {
        c.blob_roots_page(BlobId::ZERO, 2)
    });
    assert!(is_invalid_frame(r), "page longer than the requested limit");

    let walk = || vec![page(false, &[a]), page(true, &[b, c])];
    assert!(is_invalid_frame(with_fake(walk(), |c| c.blob_roots(2))));
    assert_eq!(with_fake(walk(), |c| c.blob_roots(3)).unwrap(), sorted);
}
