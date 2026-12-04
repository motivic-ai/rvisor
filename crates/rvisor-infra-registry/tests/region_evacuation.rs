#![forbid(unsafe_code)]

//! End-to-end integration tests for multi-region replication status, region health/blackout
//! transitions, planned region-evacuation closure copy, and GC sweep-pause gating.

use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{
    BlobClass, BlobError, BlobId, BlobMeta, BlobStore, EvacuationConfig, FamilyArenaStore,
    IndexEnvelope, IndexKind, LocalDirStore, ReplicatedRegionStore, ReplicationConfig,
    ReplicationTopology, format_key, hash_data, hash_index,
};
use rvisor_infra_registry::{
    BuildEntry, Clock, FamilyCollector, FamilyRegistry, GarbageCollector, GcConfig, HttpRequest,
    InMemoryLiveRootSource, InMemoryVolumeRootSource, LiveRootSource, LocalStagingTier,
    ManifestRegistry, ManualClock, ProfileHintKey, RegionHealthState, RegionReplicationController,
    RegistryError, RegistryHttpHandler, RegistryHttpServer, SnapshotEntry, StagingGarbageCollector,
    StagingGcConfig, StagingTier, SweepGate, VolumeRootSource, VolumeRoots,
    verify_reachable_closure,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-reg-evac-{label}-{}-{n}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system time")
        .as_millis() as u64
}

fn http_request(addr: SocketAddr, method: &str, target: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("read timeout");
    let req = format!(
        "{method} {target} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut raw = String::new();
    stream.read_to_string(&mut raw).expect("read response");
    let status_line = raw.lines().next().unwrap_or("");
    let code = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .expect("parse HTTP status");
    let resp_body = raw
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_owned())
        .unwrap_or_default();
    (code, resp_body)
}

fn put_data_blob(store: &dyn BlobStore, payload: &[u8]) -> BlobId {
    let (id, _) = store.put_data(payload).expect("put data blob");
    id
}

fn put_index_blob(store: &dyn BlobStore, kind: IndexKind, refs: Vec<BlobId>, tag: &[u8]) -> BlobId {
    let env = IndexEnvelope::new(kind, refs, tag.to_vec());
    let (id, _) = store.put_index(&env).expect("put index blob");
    id
}

fn make_two_level_closure(store: &dyn BlobStore, label: &str) -> (BlobId, BlobId, BlobId) {
    let leaf = put_data_blob(store, format!("leaf-data-{label}").as_bytes());
    let mid = put_index_blob(
        store,
        IndexKind::ExtentTreeNode,
        vec![leaf],
        format!("mid-{label}").as_bytes(),
    );
    let root = put_index_blob(
        store,
        IndexKind::Manifest,
        vec![mid],
        format!("root-{label}").as_bytes(),
    );
    (root, mid, leaf)
}

fn extract_json_usize(body: &str, key: &str) -> usize {
    let needle = format!("\"{key}\":");
    let start = body
        .find(&needle)
        .unwrap_or_else(|| panic!("missing key {key} in {body}"))
        + needle.len();
    let rest = &body[start..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits
        .parse::<usize>()
        .unwrap_or_else(|_| panic!("invalid usize for {key} in {body}"))
}

// -----------------------------------------------------------------------------
// Deterministic Gate Helper for Concurrency Tests
// -----------------------------------------------------------------------------

struct StepGate {
    state: Mutex<(bool, bool)>, // (entered, released)
    cv: Condvar,
}

impl StepGate {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            cv: Condvar::new(),
        }
    }

    fn arrive_and_wait(&self) {
        let mut g = self.state.lock().unwrap();
        g.0 = true;
        self.cv.notify_all();
        while !g.1 {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn wait_until_entered(&self) {
        let mut g = self.state.lock().unwrap();
        while !g.0 {
            g = self.cv.wait(g).unwrap();
        }
    }

    fn release(&self) {
        let mut g = self.state.lock().unwrap();
        g.1 = true;
        self.cv.notify_all();
    }
}

// -----------------------------------------------------------------------------
// Test 1: Replication status & region state transitions via HTTP
// -----------------------------------------------------------------------------

#[test]
fn replication_status_and_region_state_transitions_via_http() {
    let tmp = TempDir::new("status-state");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());

    let mut topology = ReplicationTopology::new();
    topology
        .add_group("us-east", ["region-a", "region-b"])
        .unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&repl_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap()
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    // First verify 501 Not Implemented when replication controller is NOT attached.
    let unconfigured = RegistryHttpHandler::new(Arc::clone(&registry), Arc::clone(&gc));
    let r501_status = unconfigured.handle(&HttpRequest {
        method: "GET".into(),
        path: "/v1/replication/status".into(),
        query: None,
        body: Vec::new(),
        peer_role: None,
    });
    assert_eq!(r501_status.status, 501);
    let r501_state = unconfigured.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-b/state".into(),
        query: None,
        body: br#"{"state":"blackout"}"#.to_vec(),
        peer_role: None,
    });
    assert_eq!(r501_state.status, 501);
    let r501_evac = unconfigured.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-a/evacuate".into(),
        query: None,
        body: br#"{"target_region":"region-b"}"#.to_vec(),
        peer_role: None,
    });
    assert_eq!(r501_evac.status, 501);

    // Attach controller and bind real HTTP server on ephemeral port.
    let controller = Arc::new(RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    ));

    let server = RegistryHttpServer::bind("127.0.0.1:0", registry, gc)
        .unwrap()
        .with_replication(Arc::clone(&controller));
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
        let _ = server.serve_forever();
    });

    // Initial GET /v1/replication/status
    let (code, body) = http_request(addr, "GET", "/v1/replication/status", "");
    assert_eq!(code, 200, "body={body}");
    assert!(
        body.contains("\"local_region\":\"region-a\""),
        "body={body}"
    );
    assert!(
        body.contains("\"us-east\":[\"region-a\",\"region-b\"]"),
        "body={body}"
    );
    assert!(
        body.contains("\"same_group_peers\":[\"region-b\"]"),
        "body={body}"
    );
    assert!(
        body.contains("\"region_states\":{\"region-a\":\"healthy\",\"region-b\":\"healthy\"}"),
        "body={body}"
    );
    assert!(body.contains("\"sweep_paused\":false"), "body={body}");
    assert!(body.contains("\"stats\":{"), "body={body}");

    // Wrong methods -> 405
    let (code, _) = http_request(addr, "POST", "/v1/replication/status", "");
    assert_eq!(code, 405);
    let (code, _) = http_request(addr, "GET", "/v1/regions/region-b/state", "");
    assert_eq!(code, 405);
    let (code, _) = http_request(addr, "GET", "/v1/regions/region-a/evacuate", "");
    assert_eq!(code, 405);

    // Invalid state -> 400; unknown region -> 404
    let (code, _) = http_request(
        addr,
        "POST",
        "/v1/regions/region-b/state",
        r#"{"state":"bogus"}"#,
    );
    assert_eq!(code, 400);
    let (code, _) = http_request(
        addr,
        "POST",
        "/v1/regions/region-z/state",
        r#"{"state":"degraded"}"#,
    );
    assert_eq!(code, 404);

    // Transition Healthy -> Degraded
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/region-b/state",
        r#"{"state":"degraded"}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(
        body.contains("\"previous_state\":\"healthy\""),
        "body={body}"
    );
    assert!(body.contains("\"state\":\"degraded\""), "body={body}");
    assert!(body.contains("\"blackout\":false"), "body={body}");
    assert!(!repl_store.is_region_blackout("region-b"));

    // Transition Degraded -> Blackout
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/region-b/state",
        r#"{"state":"blackout"}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(
        body.contains("\"previous_state\":\"degraded\""),
        "body={body}"
    );
    assert!(body.contains("\"state\":\"blackout\""), "body={body}");
    assert!(body.contains("\"blackout\":true"), "body={body}");
    assert!(repl_store.is_region_blackout("region-b"));

    // Write a blob while region-b is blacked out -> outbound replication MUST skip region-b.
    let blacked_out_blob = put_data_blob(repl_store.as_ref(), b"written-during-blackout");
    let flush = repl_store
        .flush_replication(Duration::from_secs(5))
        .unwrap();
    assert!(flush.drained);
    assert!(
        peer_dir.head(&blacked_out_blob).unwrap().is_none(),
        "blacked-out peer must not receive replicated blobs"
    );
    assert!(
        flush.stats.blackout_skips >= 1,
        "expected blackout_skips >= 1, got {:?}",
        flush.stats
    );

    // Transition Blackout -> Recovering -> Healthy (clears blackout)
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/region-b/state",
        r#"{"state":"recovering"}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains("\"blackout\":false"), "body={body}");
    assert!(!repl_store.is_region_blackout("region-b"));

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/region-b/state",
        r#"{"state":"healthy"}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(
        body.contains("\"previous_state\":\"recovering\""),
        "body={body}"
    );
    assert!(body.contains("\"state\":\"healthy\""), "body={body}");
    assert!(body.contains("\"blackout\":false"), "body={body}");

    // Write a new blob after recovery -> outbound replication resumes to region-b!
    let resumed_blob = put_data_blob(repl_store.as_ref(), b"written-after-recovery");
    let flush = repl_store
        .flush_replication(Duration::from_secs(5))
        .unwrap();
    assert!(flush.drained);
    assert!(
        peer_dir.head(&resumed_blob).unwrap().is_some(),
        "recovered peer must resume receiving replicated blobs"
    );
}

// -----------------------------------------------------------------------------
// Test 2: Planned region evacuation copies all 4 live root sources & converges under churn
// -----------------------------------------------------------------------------

struct ChurnLiveRootSource {
    initial_roots: Vec<BlobId>,
    mid_evac_root: BlobId,
    calls: AtomicUsize,
}

impl LiveRootSource for ChurnLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        let mut out = self.initial_roots.clone();
        if call >= 1 {
            out.push(self.mid_evac_root);
        }
        Ok(out)
    }
}

#[test]
fn planned_region_evacuation_copies_all_live_root_closures_and_converges_under_churn() {
    let tmp = TempDir::new("evac-churn");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());

    // Put region-a and region-b in separate groups (or ungrouped) so background replication does
    // not pre-copy blobs — evacuation itself must copy every live root closure!
    let mut topology = ReplicationTopology::new();
    topology.add_group("grp-a", ["region-a"]).unwrap();
    topology.add_group("grp-b", ["region-b"]).unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));

    // 1. ManifestRegistry roots: template + snapshot + build + reservation
    let (tmpl_root, _, _) = make_two_level_closure(local_dir.as_ref(), "template");
    registry.register_template("app", tmpl_root, 1).unwrap();

    let (snap_root, _, _) = make_two_level_closure(local_dir.as_ref(), "snapshot");
    registry
        .register_snapshot(SnapshotEntry {
            snapshot_id: "snap-1".into(),
            tenant_id: 42,
            manifest: snap_root,
            created_unix_ms: clock.now_unix_ms(),
            expires_unix_ms: None,
        })
        .unwrap();

    let (build_root, _, _) = make_two_level_closure(local_dir.as_ref(), "build");
    registry
        .register_build(BuildEntry {
            build_version: "1.0.0".into(),
            build_index: build_root,
            min_schema_epoch: 1,
            max_schema_epoch: 1,
            active: true,
        })
        .unwrap();

    let reserved_blob = put_data_blob(local_dir.as_ref(), b"reserved-live-blob");
    registry.reserve_blobs(&[reserved_blob], 60_000).unwrap();

    // 2. LiveRootSource roots (initial + mid-evacuation churn root injected on pass 2)
    let (job_root, _, _) = make_two_level_closure(local_dir.as_ref(), "live-job");
    let (churn_root, _, _) = make_two_level_closure(local_dir.as_ref(), "churn-job");
    let live_roots = Arc::new(ChurnLiveRootSource {
        initial_roots: vec![job_root],
        mid_evac_root: churn_root,
        calls: AtomicUsize::new(0),
    });

    // 3. VolumeRootSource root
    let (vol_root, _, _) = make_two_level_closure(local_dir.as_ref(), "volume");
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    volume_roots.set_roots(VolumeRoots {
        root_index_blobs: vec![vol_root],
        unflushed_tail_blobs: Vec::new(),
    });

    // 4. FamilyRegistry roots (active family base_image + profile hint)
    let (fam_base_root, _, _) = make_two_level_closure(local_dir.as_ref(), "family-base");
    let (fam_hint_blob, _, _) = make_two_level_closure(local_dir.as_ref(), "family-profile-hint");
    let families = Arc::new(FamilyRegistry::new(Arc::clone(&clock) as Arc<_>));
    let fam_id = families.create_family(Some(fam_base_root));
    families.put_profile_hint(
        ProfileHintKey {
            target_blob: fam_base_root,
            workload_key: "boot".into(),
            tenant_id: 7,
        },
        fam_hint_blob,
        None,
        1,
        60_000,
    );
    assert!(fam_id.0 >= 1);

    // 5. Unreachable orphan blob (MUST NOT be copied to region-b!)
    let orphan_blob = put_data_blob(local_dir.as_ref(), b"unreachable-orphan-blob");

    let sweep_gate = Arc::new(SweepGate::new());
    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&repl_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap()
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arenas")).unwrap());
    let controller = Arc::new(
        RegionReplicationController::new(
            Arc::clone(&repl_store),
            Arc::clone(&registry),
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&sweep_gate),
        )
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena)),
    );

    let server = RegistryHttpServer::bind("127.0.0.1:0", registry, gc)
        .unwrap()
        .with_replication(Arc::clone(&controller));
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
        let _ = server.serve_forever();
    });

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/region-a/evacuate",
        r#"{"target_region":"region-b"}"#,
    );
    assert_eq!(code, 200, "body={body}");
    assert!(body.contains("\"converged\":true"), "body={body}");
    let passes = extract_json_usize(&body, "passes");
    assert!(
        passes >= 3,
        "expected >= 3 passes due to mid-evacuation churn (pass1 copy, pass2 churn copy, pass3 zero-copy converge), got {passes}, body={body}"
    );

    // Every live root's full IndexEnvelope closure must pass verify_reachable_closure in region-b.
    let expected_roots = vec![
        tmpl_root,
        snap_root,
        build_root,
        reserved_blob,
        job_root,
        churn_root,
        vol_root,
        fam_base_root,
        fam_hint_blob,
    ];
    let dangling = verify_reachable_closure(peer_dir.as_ref(), &expected_roots).unwrap();
    assert!(
        dangling.is_empty(),
        "expected zero dangling refs in target region-b, got {dangling:?}"
    );

    // Unreachable orphan blob MUST NOT be copied.
    assert!(
        peer_dir.head(&orphan_blob).unwrap().is_none(),
        "unreachable orphan blob must not be copied during evacuation"
    );
}

// -----------------------------------------------------------------------------
// Test 3: Sweep-pause guard blocks GC during evacuation & waits for active sweep
// -----------------------------------------------------------------------------

struct BlockingLiveRootSource {
    roots: Vec<BlobId>,
    gate: Arc<StepGate>,
    fail_on_call: AtomicBool,
    armed: AtomicBool,
}

impl LiveRootSource for BlockingLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.gate.arrive_and_wait();
        }
        if self.fail_on_call.load(Ordering::SeqCst) {
            return Err(RegistryError::RootSource {
                source: "live_jobs",
                message: "simulated live root source outage".into(),
            });
        }
        Ok(self.roots.clone())
    }
}

struct BlockingListStore {
    inner: Arc<dyn BlobStore>,
    list_gate: Arc<StepGate>,
    armed: AtomicBool,
}

impl BlobStore for BlockingListStore {
    fn put(&self, id: &BlobId, data: &[u8]) -> Result<BlobMeta, BlobError> {
        self.inner.put(id, data)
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

    fn list(&self, class: Option<BlobClass>) -> Result<Vec<(BlobId, BlobMeta)>, BlobError> {
        if self.armed.swap(false, Ordering::SeqCst) {
            self.list_gate.arrive_and_wait();
        }
        self.inner.list(class)
    }

    fn delete(&self, id: &BlobId, expected_version: Option<&str>) -> Result<bool, BlobError> {
        self.inner.delete(id, expected_version)
    }
}

#[test]
fn sweep_pause_guard_blocks_gc_during_evacuation_and_waits_for_active_sweep() {
    let tmp = TempDir::new("sweep-pause");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arenas")).unwrap());

    let mut topology = ReplicationTopology::new();
    topology.add_group("grp-a", ["region-a"]).unwrap();
    topology.add_group("grp-b", ["region-b"]).unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let live_blob = put_data_blob(local_dir.as_ref(), b"live-blob-for-pause-test");
    let orphan_blob = put_data_blob(local_dir.as_ref(), b"orphan-blob-for-pause-test");

    // Advance clock well past grace period so GC would delete `orphan_blob` when allowed.
    let base_now = now_unix_ms() + 10 * 60 * 60 * 1000;
    let clock = Arc::new(ManualClock::new(base_now));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    let families = Arc::new(FamilyRegistry::new(Arc::clone(&clock) as Arc<_>));
    let sweep_gate = Arc::new(SweepGate::new());

    let evac_gate = Arc::new(StepGate::new());
    let live_roots = Arc::new(BlockingLiveRootSource {
        roots: vec![live_blob],
        gate: Arc::clone(&evac_gate),
        fail_on_call: AtomicBool::new(false),
        armed: AtomicBool::new(true),
    });
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());

    let list_gate = Arc::new(StepGate::new());
    let gc_store = Arc::new(BlockingListStore {
        inner: Arc::clone(&repl_store) as Arc<dyn BlobStore>,
        list_gate: Arc::clone(&list_gate),
        armed: AtomicBool::new(false),
    });

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&gc_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap()
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    let family_collector = Arc::new(
        FamilyCollector::new(
            Arc::clone(&families),
            Arc::clone(&arena),
            Arc::clone(&clock) as Arc<_>,
            0,
            0.5,
        )
        .unwrap()
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    let controller = Arc::new(
        RegionReplicationController::new(
            Arc::clone(&repl_store),
            Arc::clone(&registry),
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&sweep_gate),
        )
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena)),
    );

    let server = RegistryHttpServer::bind("127.0.0.1:0", Arc::clone(&registry), Arc::clone(&gc))
        .unwrap()
        .with_families(Arc::clone(&families), Arc::clone(&family_collector))
        .with_replication(Arc::clone(&controller));
    let addr = server.local_addr().unwrap();
    thread::spawn(move || {
        let _ = server.serve_forever();
    });

    // --- Direction A: Pause mid-evacuation -> GC endpoints return 409 Conflict ---
    let evac_handle = thread::spawn(move || {
        http_request(
            addr,
            "POST",
            "/v1/regions/region-a/evacuate",
            r#"{"target_region":"region-b"}"#,
        )
    });

    evac_gate.wait_until_entered();

    let (status_code, status_body) = http_request(addr, "GET", "/v1/replication/status", "");
    assert_eq!(status_code, 200);
    assert!(
        status_body.contains("\"sweep_paused\":true"),
        "expected sweep_paused:true during evacuation, got {status_body}"
    );

    let (gc_code, gc_body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(
        gc_code, 409,
        "expected 409 Conflict for /v1/gc/run, got {gc_body}"
    );

    let (fam_gc_code, fam_gc_body) = http_request(addr, "POST", "/v1/gc/families/run", "");
    assert_eq!(
        fam_gc_code, 409,
        "expected 409 Conflict for /v1/gc/families/run, got {fam_gc_body}"
    );

    // Nothing was deleted while paused.
    assert!(local_dir.head(&orphan_blob).unwrap().is_some());

    // Release evacuation barrier and wait for evacuation to finish.
    evac_gate.release();
    let (evac_code, evac_body) = evac_handle.join().unwrap();
    assert_eq!(evac_code, 200, "evac_body={evac_body}");

    let (status_code, status_body) = http_request(addr, "GET", "/v1/replication/status", "");
    assert_eq!(status_code, 200);
    assert!(
        status_body.contains("\"sweep_paused\":false"),
        "body={status_body}"
    );

    // --- Direction B: Evacuation error drops pause guard via RAII ---
    live_roots.fail_on_call.store(true, Ordering::SeqCst);
    let err = controller
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap_err();
    assert!(
        matches!(err, RegistryError::RootSource { .. }),
        "got {err:?}"
    );
    assert!(
        !sweep_gate.is_paused(),
        "pause guard must be dropped on evacuation error"
    );
    live_roots.fail_on_call.store(false, Ordering::SeqCst);

    // GC succeeds normally now that evacuation is done.
    let (gc_code, gc_body) = http_request(addr, "POST", "/v1/gc/run", "");
    assert_eq!(gc_code, 200, "gc_body={gc_body}");
    assert!(
        local_dir.head(&orphan_blob).unwrap().is_none(),
        "orphan blob should be deleted once sweep resumes"
    );
    assert!(local_dir.head(&live_blob).unwrap().is_some());

    // --- Direction C: Active GC sweep blocks evacuation until sweep exits ---
    // Arm the list_gate so GC pauses inside sweep(), and arm a fresh evac_gate to detect
    // when evacuation enters pass 1.
    let pass1_started = Arc::new(AtomicBool::new(false));
    struct NotifyRootSource {
        roots: Vec<BlobId>,
        started: Arc<AtomicBool>,
    }
    impl LiveRootSource for NotifyRootSource {
        fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
            self.started.store(true, Ordering::SeqCst);
            Ok(self.roots.clone())
        }
    }

    let notify_roots = Arc::new(NotifyRootSource {
        roots: vec![live_blob],
        started: Arc::clone(&pass1_started),
    });
    let controller_c = Arc::new(RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        notify_roots,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    ));

    gc_store.armed.store(true, Ordering::SeqCst);
    let gc_clone = Arc::clone(&gc);
    let sweep_thread = thread::spawn(move || gc_clone.collect());

    // Wait until GC is actively inside sweep() (holding SweepRunGuard).
    list_gate.wait_until_entered();
    assert_eq!(sweep_gate.active_sweeps(), 1);

    // Start evacuation on another thread; it must acquire active_pauses > 0 and WAIT
    // without entering pass 1 until the active sweep exits!
    let ctrl_clone = Arc::clone(&controller_c);
    let evac_thread = thread::spawn(move || {
        ctrl_clone.evacuate_region("region-a", "region-b", &EvacuationConfig::default())
    });

    // Wait until acquire_sweep_pause has registered the pause on sweep_gate.
    while !sweep_gate.is_paused() {
        thread::yield_now();
    }
    assert!(
        !pass1_started.load(Ordering::SeqCst),
        "evacuation must NOT enter pass 1 while an active GC sweep is still in flight"
    );

    // Release the active sweep; both threads must now complete cleanly.
    list_gate.release();
    let sweep_res = sweep_thread.join().unwrap();
    assert!(sweep_res.is_ok(), "active sweep failed: {sweep_res:?}");

    let evac_res = evac_thread.join().unwrap();
    assert!(evac_res.is_ok(), "evacuation failed: {evac_res:?}");
    assert!(pass1_started.load(Ordering::SeqCst));
    assert!(!sweep_gate.is_paused());
    assert_eq!(sweep_gate.active_sweeps(), 0);
}

// -----------------------------------------------------------------------------
// Test 4: Evacuation fail-closed validation
// -----------------------------------------------------------------------------

struct FailingVolumeRootSource;

impl VolumeRootSource for FailingVolumeRootSource {
    fn live_volume_roots(&self) -> Result<VolumeRoots, RegistryError> {
        Err(RegistryError::RootSource {
            source: "volumes",
            message: "simulated volume root source outage".into(),
        })
    }
}

struct FailingLiveRootSource;

impl LiveRootSource for FailingLiveRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        Err(RegistryError::RootSource {
            source: "live_jobs",
            message: "simulated live job root source outage".into(),
        })
    }
}

#[test]
fn evacuation_fail_closed_validation() {
    let tmp = TempDir::new("evac-validation");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());

    let mut topology = ReplicationTopology::new();
    topology
        .add_group("us-east", ["region-a", "region-b"])
        .unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&repl_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap(),
    );

    let controller = Arc::new(RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    ));

    let handler = RegistryHttpHandler::new(Arc::clone(&registry), Arc::clone(&gc))
        .with_replication(Arc::clone(&controller));

    let post = |path: &str, body: &str| {
        handler.handle(&HttpRequest {
            method: "POST".into(),
            path: path.into(),
            query: None,
            body: body.as_bytes().to_vec(),
            peer_role: None,
        })
    };

    // Self-evacuation -> 400
    assert_eq!(
        post(
            "/v1/regions/region-a/evacuate",
            r#"{"target_region":"region-a"}"#
        )
        .status,
        400
    );

    // Non-local source <id> -> 400
    assert_eq!(
        post(
            "/v1/regions/region-b/evacuate",
            r#"{"target_region":"region-a"}"#
        )
        .status,
        400
    );

    // Unknown target -> 404
    assert_eq!(
        post(
            "/v1/regions/region-a/evacuate",
            r#"{"target_region":"region-unknown"}"#
        )
        .status,
        404
    );

    // max_passes: 0 -> 400
    assert_eq!(
        post(
            "/v1/regions/region-a/evacuate",
            r#"{"target_region":"region-b","max_passes":0}"#
        )
        .status,
        400
    );

    // Blacked-out target -> 409 Conflict
    controller
        .set_region_state("region-b", RegionHealthState::Blackout)
        .unwrap();
    assert_eq!(
        post(
            "/v1/regions/region-a/evacuate",
            r#"{"target_region":"region-b"}"#
        )
        .status,
        409
    );
    controller
        .set_region_state("region-b", RegionHealthState::Healthy)
        .unwrap();

    // Failing LiveRootSource -> fail closed
    let ctrl_bad_live = RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::new(FailingLiveRootSource),
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    );
    let err = ctrl_bad_live
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap_err();
    assert!(matches!(
        err,
        RegistryError::RootSource {
            source: "live_jobs",
            ..
        }
    ));
    assert!(!sweep_gate.is_paused());

    // Failing VolumeRootSource -> fail closed
    let ctrl_bad_vol = RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::new(FailingVolumeRootSource),
        Arc::clone(&sweep_gate),
    );
    let err = ctrl_bad_vol
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap_err();
    assert!(matches!(
        err,
        RegistryError::RootSource {
            source: "volumes",
            ..
        }
    ));
    assert!(!sweep_gate.is_paused());
}

// -----------------------------------------------------------------------------
// Test 5: Black-box daemon CLI integration test for replication & evacuation
// -----------------------------------------------------------------------------

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn try_wait(&mut self) -> Option<std::process::ExitStatus> {
        self.0.as_mut().and_then(|c| c.try_wait().ok()).flatten()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, child: &mut ChildGuard) -> SocketAddr {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Ok(raw) = fs::read_to_string(path)
            && let Ok(addr) = raw.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        if let Some(status) = child.try_wait() {
            panic!("rvisor-infra-registry exited early before writing addr file: {status}");
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for addr file {path:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn registry_binary_serves_replication_status_state_and_evacuation() {
    let tmp = TempDir::new("daemon-evac");
    let local_dir_path = tmp.path().join("us-east-1");
    let peer_dir_path = tmp.path().join("us-west-2");
    let state_dir_path = tmp.path().join("state");
    let addr_file = tmp.path().join("addr");

    // Populate a real template index + leaf blob closure in us-east-1.
    let local_store = LocalDirStore::open(&local_dir_path).expect("open local store");
    let (root, mid, leaf) = make_two_level_closure(&local_store, "daemon-app");

    let peer_arg = format!("us-west-2={}", peer_dir_path.display());
    let child = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-registry"))
        .arg("--listen")
        .arg("127.0.0.1:0")
        .arg("--addr-file")
        .arg(&addr_file)
        .arg("--blob-dir")
        .arg(&local_dir_path)
        .arg("--state-dir")
        .arg(&state_dir_path)
        .arg("--region")
        .arg("us-east-1")
        .arg("--replication-group")
        .arg("us=us-east-1,us-west-2")
        .arg("--peer-blob-dir")
        .arg(&peer_arg)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn rvisor-infra-registry");
    let mut guard = ChildGuard(Some(child));

    let addr = wait_for_addr_file(&addr_file, &mut guard);

    // Register template via POST /v1/templates/app.
    let manifest_key = format_key(&root).expect("format root key");
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/templates/app",
        &format!(r#"{{"manifest":"{manifest_key}","schema_epoch":1}}"#),
    );
    assert_eq!(code, 200, "POST /v1/templates/app body={body}");

    // Verify GET /v1/replication/status.
    let (code, body) = http_request(addr, "GET", "/v1/replication/status", "");
    assert_eq!(code, 200, "GET /v1/replication/status body={body}");
    assert!(
        body.contains("\"local_region\":\"us-east-1\""),
        "body={body}"
    );
    assert!(
        body.contains("\"same_group_peers\":[\"us-west-2\"]"),
        "body={body}"
    );
    assert!(body.contains("\"sweep_paused\":false"), "body={body}");

    // Transition us-west-2 -> blackout -> evacuate must return 409 Conflict -> back to healthy.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/us-west-2/state",
        r#"{"state":"blackout"}"#,
    );
    assert_eq!(code, 200, "blackout transition body={body}");
    assert!(body.contains("\"blackout\":true"), "body={body}");

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/us-east-1/evacuate",
        r#"{"target_region":"us-west-2"}"#,
    );
    assert_eq!(
        code, 409,
        "expected 409 Conflict when target region is in blackout, got {code} body={body}"
    );

    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/us-west-2/state",
        r#"{"state":"healthy"}"#,
    );
    assert_eq!(code, 200, "healthy transition body={body}");
    assert!(body.contains("\"blackout\":false"), "body={body}");

    // Evacuate us-east-1 -> us-west-2 and verify convergence + copied closure in us-west-2.
    let (code, body) = http_request(
        addr,
        "POST",
        "/v1/regions/us-east-1/evacuate",
        r#"{"target_region":"us-west-2"}"#,
    );
    assert_eq!(code, 200, "evacuate body={body}");
    assert!(body.contains("\"converged\":true"), "body={body}");
    let copied = extract_json_usize(&body, "blobs_copied");
    assert!(
        copied > 0,
        "expected blobs_copied > 0, got {copied}, body={body}"
    );

    let peer_store = LocalDirStore::open(&peer_dir_path).expect("open peer store");
    for (label, id) in [("root", root), ("mid", mid), ("leaf", leaf)] {
        assert!(
            peer_store.head(&id).expect("peer head").is_some(),
            "expected {label} blob {id:?} to exist in us-west-2 after evacuation"
        );
    }
    let dangling = verify_reachable_closure(&peer_store, &[root]).expect("verify peer closure");
    assert!(
        dangling.is_empty(),
        "expected zero dangling refs in us-west-2, got {dangling:?}"
    );
}

// -----------------------------------------------------------------------------
// Test 6 (Finding 1): Family-arena-scoped snapshots evacuate shared descendants
// -----------------------------------------------------------------------------

#[test]
fn family_arena_scoped_snapshot_evacuates_shared_descendants_without_not_found() {
    let tmp = TempDir::new("evac-family-arena");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());
    let arena = Arc::new(FamilyArenaStore::open(tmp.path().join("arenas")).unwrap());

    let mut topology = ReplicationTopology::new();
    topology.add_group("grp-a", ["region-a"]).unwrap();
    topology.add_group("grp-b", ["region-b"]).unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    // Shared-store blobs referenced by a family-arena-scoped snapshot chain.
    let (fam_base_root, _, _) = make_two_level_closure(local_dir.as_ref(), "fam-base");
    let (shared_fs_root, shared_fs_mid, shared_fs_leaf) =
        make_two_level_closure(local_dir.as_ref(), "shared-fs-descendant");
    let shared_direct_blob = put_data_blob(local_dir.as_ref(), b"shared-direct-from-arena");
    let orphan_shared_blob = put_data_blob(local_dir.as_ref(), b"unreferenced-shared-orphan");

    let families = Arc::new(FamilyRegistry::new(Arc::clone(&clock) as Arc<_>));
    let fam_id = families.create_family(Some(fam_base_root));

    // Store a nested family-arena-scoped snapshot graph ONLY in `FamilyArenaStore`:
    //   arena_snap_root (arena) -> [arena_child_idx (arena), shared_direct_blob (shared)]
    //   arena_child_idx (arena) -> [shared_fs_root (shared), arena_delta_data (arena)]
    let fam_store = arena.family_store(fam_id).unwrap();
    let arena_delta_data = put_data_blob(fam_store.as_ref(), b"arena-only-delta-page");
    let arena_child_idx = put_index_blob(
        fam_store.as_ref(),
        IndexKind::ExtentTreeNode,
        vec![shared_fs_root, arena_delta_data],
        b"arena-child-idx",
    );
    let arena_snap_root = put_index_blob(
        fam_store.as_ref(),
        IndexKind::Manifest,
        vec![arena_child_idx, shared_direct_blob],
        b"arena-snap-root",
    );
    // Confirm the arena snapshot does NOT exist in `local_dir` (shared store).
    assert!(local_dir.head(&arena_snap_root).unwrap().is_none());
    assert!(local_dir.head(&arena_child_idx).unwrap().is_none());

    families
        .register_pinned_snapshot(arena_snap_root, Some(fam_id), 256)
        .unwrap();

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&repl_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap()
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena))
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    let controller = Arc::new(
        RegionReplicationController::new(
            Arc::clone(&repl_store),
            Arc::clone(&registry),
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&sweep_gate),
        )
        .with_family_registry(Arc::clone(&families), Arc::clone(&arena)),
    );

    let handler = RegistryHttpHandler::new(Arc::clone(&registry), Arc::clone(&gc))
        .with_replication(Arc::clone(&controller));

    let resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-a/evacuate".into(),
        query: None,
        body: br#"{"target_region":"region-b"}"#.to_vec(),
        peer_role: None,
    });
    let body = String::from_utf8(resp.body).unwrap();
    assert_eq!(resp.status, 200, "body={body}");
    assert!(body.contains("\"converged\":true"), "body={body}");

    // Every shared blob reachable through the family-arena snapshot must exist in region-b.
    let expected_shared = vec![fam_base_root, shared_fs_root, shared_direct_blob];
    let dangling = verify_reachable_closure(peer_dir.as_ref(), &expected_shared).unwrap();
    assert!(
        dangling.is_empty(),
        "expected zero dangling refs in region-b, got {dangling:?}"
    );
    assert!(peer_dir.head(&shared_fs_mid).unwrap().is_some());
    assert!(peer_dir.head(&shared_fs_leaf).unwrap().is_some());

    // Arena-only blobs and unreferenced shared orphans must NOT be in region-b.
    assert!(peer_dir.head(&arena_snap_root).unwrap().is_none());
    assert!(peer_dir.head(&arena_child_idx).unwrap().is_none());
    assert!(peer_dir.head(&arena_delta_data).unwrap().is_none());
    assert!(peer_dir.head(&orphan_shared_blob).unwrap().is_none());

    // Fail-closed check: a family-scoped snapshot missing from BOTH shared store and arena
    // must abort evacuation with RegistryError::MarkAborted (409 Conflict).
    let missing_snap_id = hash_index(b"missing-from-both-stores");
    families
        .register_pinned_snapshot(missing_snap_id, Some(fam_id), 64)
        .unwrap();
    let err = controller
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap_err();
    assert!(
        matches!(err, RegistryError::MarkAborted { .. }),
        "expected MarkAborted for missing family-arena index root, got {err:?}"
    );
    assert!(!sweep_gate.is_paused());
}

// -----------------------------------------------------------------------------
// Test 7 (Finding 2): Un-uploaded pre-upload reservations do not abort evacuation
// -----------------------------------------------------------------------------

struct MidEvacUploadRootSource {
    initial_root: BlobId,
    store: Arc<LocalDirStore>,
    late_payload: Vec<u8>,
    late_id: BlobId,
    calls: AtomicUsize,
}

impl LiveRootSource for MidEvacUploadRootSource {
    fn live_job_roots(&self) -> Result<Vec<BlobId>, RegistryError> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 1 {
            // Simulate an uploader finishing its upload of a pre-reserved blob between pass 1
            // and pass 2 of evacuation!
            self.store.put(&self.late_id, &self.late_payload).unwrap();
        }
        Ok(vec![self.initial_root])
    }
}

#[test]
fn unuploaded_reservation_does_not_abort_evacuation_and_mid_evac_upload_is_copied() {
    let tmp = TempDir::new("evac-reservations");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            ReplicationTopology::new(),
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));

    let initial_root = put_data_blob(local_dir.as_ref(), b"initial-committed-live-blob");

    // Pre-upload reservations for two blobs not yet uploaded to `local_dir`:
    // 1. `never_uploaded_id`: stays absent throughout evacuation (must NOT abort).
    // 2. `late_upload_id`: uploaded between pass 1 and pass 2 (must be picked up and copied!).
    let never_uploaded_id = hash_data(b"still-in-flight-never-lands");
    let late_payload = b"reserved-then-uploaded-mid-evacuation".to_vec();
    let late_upload_id = hash_data(&late_payload);
    registry
        .reserve_blobs(&[never_uploaded_id, late_upload_id], 60_000)
        .unwrap();

    assert!(local_dir.head(&never_uploaded_id).unwrap().is_none());
    assert!(local_dir.head(&late_upload_id).unwrap().is_none());

    let live_roots = Arc::new(MidEvacUploadRootSource {
        initial_root,
        store: Arc::clone(&local_dir),
        late_payload,
        late_id: late_upload_id,
        calls: AtomicUsize::new(0),
    });
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    let controller = Arc::new(RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    ));

    let report = controller
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap();
    assert!(report.converged, "report={report:?}");
    assert!(
        report.passes >= 3,
        "expected >= 3 passes (pass1 initial, pass2 late upload, pass3 converge), got {report:?}"
    );
    assert!(peer_dir.head(&initial_root).unwrap().is_some());
    assert!(
        peer_dir.head(&late_upload_id).unwrap().is_some(),
        "reserved blob uploaded mid-evacuation must be copied before convergence"
    );
    assert!(
        peer_dir.head(&never_uploaded_id).unwrap().is_none(),
        "never-uploaded reservation should simply be skipped without aborting"
    );

    // Committed roots MUST remain strictly fail-closed!
    let missing_committed = hash_index(b"missing-committed-template");
    registry
        .register_template("broken-app", missing_committed, 1)
        .unwrap();
    let err = controller
        .evacuate_region("region-a", "region-b", &EvacuationConfig::default())
        .unwrap_err();
    assert!(
        matches!(err, RegistryError::Blob(BlobError::NotFound(id)) if id == missing_committed),
        "expected strict BlobError::NotFound for missing committed root, got {err:?}"
    );
    assert!(!sweep_gate.is_paused());
}

// -----------------------------------------------------------------------------
// Test 8 (Finding 3): Ungrouped peer stores & topology-only regions without peer stores
// -----------------------------------------------------------------------------

#[test]
fn ungrouped_peer_stores_work_and_topology_only_regions_without_peer_store_return_400() {
    let tmp = TempDir::new("evac-peer-regions");
    let local_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-a")).unwrap());
    let peer_b_dir = Arc::new(LocalDirStore::open(tmp.path().join("region-b")).unwrap());

    // Configure topology with another group containing `region-c` (NO peer store configured),
    // while `region-b` is an ungrouped/out-of-group peer WITH a configured peer store.
    let mut topology = ReplicationTopology::new();
    topology.add_group("grp-c", ["region-c"]).unwrap();

    let mut peers: BTreeMap<String, Arc<dyn BlobStore>> = BTreeMap::new();
    peers.insert(
        "region-b".into(),
        Arc::clone(&peer_b_dir) as Arc<dyn BlobStore>,
    );

    let repl_store = Arc::new(
        ReplicatedRegionStore::new(
            "region-a",
            Arc::clone(&local_dir) as Arc<dyn BlobStore>,
            topology,
            peers,
            ReplicationConfig::default(),
        )
        .unwrap(),
    );
    assert_eq!(repl_store.peer_regions(), vec!["region-b".to_owned()]);
    assert!(repl_store.has_peer_store("region-b"));
    assert!(!repl_store.has_peer_store("region-c"));

    let clock = Arc::new(ManualClock::new(now_unix_ms()));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    let (tmpl_root, _, _) = make_two_level_closure(local_dir.as_ref(), "ungrouped-peer-tmpl");
    registry.register_template("app", tmpl_root, 1).unwrap();

    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    let gc = Arc::new(
        GarbageCollector::new(
            GcConfig::default(),
            Arc::clone(&registry),
            Arc::clone(&repl_store) as Arc<dyn BlobStore>,
            Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
            Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
            Arc::clone(&clock) as Arc<_>,
        )
        .unwrap()
        .with_sweep_gate(Arc::clone(&sweep_gate)),
    );

    let controller = Arc::new(RegionReplicationController::new(
        Arc::clone(&repl_store),
        Arc::clone(&registry),
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&sweep_gate),
    ));

    let handler = RegistryHttpHandler::new(Arc::clone(&registry), Arc::clone(&gc))
        .with_replication(Arc::clone(&controller));

    // 1. GET /v1/replication/status includes local region-a, ungrouped peer region-b, and topology region-c.
    let status_resp = handler.handle(&HttpRequest {
        method: "GET".into(),
        path: "/v1/replication/status".into(),
        query: None,
        body: Vec::new(),
        peer_role: None,
    });
    let status_body = String::from_utf8(status_resp.body).unwrap();
    assert_eq!(status_resp.status, 200, "body={status_body}");
    assert!(
        status_body.contains(
            "\"region_states\":{\"region-a\":\"healthy\",\"region-b\":\"healthy\",\"region-c\":\"healthy\"}"
        ),
        "body={status_body}"
    );

    // 2. Ungrouped peer `region-b` accepts POST /v1/regions/region-b/state.
    let state_resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-b/state".into(),
        query: None,
        body: br#"{"state":"degraded"}"#.to_vec(),
        peer_role: None,
    });
    assert_eq!(state_resp.status, 200);
    let state_resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-b/state".into(),
        query: None,
        body: br#"{"state":"healthy"}"#.to_vec(),
        peer_role: None,
    });
    assert_eq!(state_resp.status, 200);

    // 3. Topology-only region `region-c` (no configured peer store) returns 400 (never 500)
    //    and leaves sweep_paused == false.
    let no_peer_resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-a/evacuate".into(),
        query: None,
        body: br#"{"target_region":"region-c"}"#.to_vec(),
        peer_role: None,
    });
    let no_peer_body = String::from_utf8(no_peer_resp.body).unwrap();
    assert_eq!(
        no_peer_resp.status, 400,
        "expected 400 for topology-only region without peer store, got {} body={no_peer_body}",
        no_peer_resp.status
    );
    assert!(
        !sweep_gate.is_paused(),
        "invalid target without peer store must never leave sweep_paused == true"
    );

    // 4. Ungrouped peer `region-b` succeeds on POST /v1/regions/region-a/evacuate!
    let evac_resp = handler.handle(&HttpRequest {
        method: "POST".into(),
        path: "/v1/regions/region-a/evacuate".into(),
        query: None,
        body: br#"{"target_region":"region-b"}"#.to_vec(),
        peer_role: None,
    });
    let evac_body = String::from_utf8(evac_resp.body).unwrap();
    assert_eq!(evac_resp.status, 200, "body={evac_body}");
    assert!(evac_body.contains("\"converged\":true"), "body={evac_body}");

    let dangling = verify_reachable_closure(peer_b_dir.as_ref(), &[tmpl_root]).unwrap();
    assert!(dangling.is_empty(), "dangling={dangling:?}");
}

// -----------------------------------------------------------------------------
// Test 9 (Finding 4): StagingGarbageCollector respects SweepGate
// -----------------------------------------------------------------------------

#[test]
fn staging_garbage_collector_respects_sweep_gate() {
    let tmp = TempDir::new("staging-sweep-gate");
    let main_store = Arc::new(LocalDirStore::open(tmp.path().join("main")).unwrap());
    let staging_store = Arc::new(LocalDirStore::open(tmp.path().join("staging")).unwrap());
    let tier = Arc::new(LocalStagingTier::new(main_store, staging_store));

    let live_blob = put_data_blob(tier.main_store(), b"staging-gc-live-blob");
    let orphan_blob = put_data_blob(tier.main_store(), b"staging-gc-orphan-blob");

    // Advance clock well past condemn and staging grace windows.
    let future_now = now_unix_ms() + 10 * 60 * 60 * 1000;
    let clock = Arc::new(ManualClock::new(future_now));
    let registry = Arc::new(ManifestRegistry::in_memory(Arc::clone(&clock) as Arc<_>));
    registry
        .register_template("live-app", live_blob, 1)
        .unwrap();
    let live_roots = Arc::new(InMemoryLiveRootSource::default());
    let volume_roots = Arc::new(InMemoryVolumeRootSource::default());
    let sweep_gate = Arc::new(SweepGate::new());

    let staging_gc = StagingGarbageCollector::new(
        StagingGcConfig::default(),
        Arc::clone(&registry),
        Arc::clone(&tier) as Arc<dyn StagingTier>,
        Arc::clone(&live_roots) as Arc<dyn LiveRootSource>,
        Arc::clone(&volume_roots) as Arc<dyn VolumeRootSource>,
        Arc::clone(&clock) as Arc<_>,
    )
    .unwrap()
    .with_sweep_gate(Arc::clone(&sweep_gate));

    // Mark succeeds even while paused (read-only phase); capture a mark to test direct sweep entry points.
    let mark = staging_gc.mark().unwrap();

    // Hold SweepPauseGuard -> every sweep/collect entry point fails closed with SweepPaused.
    let pause = sweep_gate.acquire_sweep_pause("evacuate region-a -> region-b");

    assert!(matches!(
        staging_gc.collect(),
        Err(RegistryError::SweepPaused { .. })
    ));
    assert!(matches!(
        staging_gc.sweep(&mark),
        Err(RegistryError::SweepPaused { .. })
    ));
    assert!(matches!(
        staging_gc.sweep_phase1_condemn(&mark),
        Err(RegistryError::SweepPaused { .. })
    ));

    // Build a phase1 result before pause or test phase2_purge while paused after releasing & re-acquiring.
    drop(pause);
    let phase1 = staging_gc.sweep_phase1_condemn(&mark).unwrap();
    assert_eq!(phase1.condemned_count, 1);

    let pause2 = sweep_gate.acquire_sweep_pause("evacuate region-a -> region-b (phase 2)");
    assert!(matches!(
        staging_gc.sweep_phase2_purge(&mark, &phase1),
        Err(RegistryError::SweepPaused { .. })
    ));
    drop(pause2);

    // After releasing the pause guard, phase2 and full collect succeed normally.
    let report = staging_gc.sweep_phase2_purge(&mark, &phase1).unwrap();
    assert_eq!(report.condemned_count, 1);
    assert!(tier.main_store().head(&live_blob).unwrap().is_some());
    assert!(tier.main_store().head(&orphan_blob).unwrap().is_none());

    let full_report = staging_gc.collect().unwrap();
    assert_eq!(full_report.marked_count, 1);
}
