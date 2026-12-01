#![forbid(unsafe_code)]

//! Cross-swath seam tests binding `rvisor-infra-registry` onto `rvisor-infra-log`
//! (`ShardLogLiveRootSource`, `LogClientLiveRootSource`, and real `rvisor-infra-registry`
//! process with `--log-addr` and `Stdio::null()` stdin).

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rvisor_blob::{BlobStore, ColdBootSpec, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_infra_log::{LogClient, LogServer, ShardLog, SharedShardLog};
use rvisor_infra_registry::{
    GarbageCollector, GcConfig, InMemoryVolumeRootSource, LogClientLiveRootSource,
    ManifestRegistry, ManualClock, RegistryError, ShardLogLiveRootSource,
};
use rvisor_protocol::{
    AffinityHint, Attempt, CreateFlags, ExitReason, ExitRecord, JobCreateRequest, JobId, JobKind,
    LeaderTerm, PlacementEpoch, PlacementRecord, RECORD_VERSION,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "rvisor-reg-log-seam-{label}-{}-{n}",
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

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn cold_boot_create_req(
    spec_id: rvisor_blob::BlobId,
    req_seq: u64,
    now_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: spec_id.tag,
        kind: JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_seq as u8; 16],
        manifest_digest: [0u8; 32],
        spec_digest: spec_id.digest,
        cpu_millis: 1000,
        memory_mib: 256,
        deadline_unix_ms: now_ms + 60_000,
        flags: CreateFlags(0),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
    }
}

fn http_request(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("read timeout");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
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

#[test]
fn shard_log_and_log_client_protect_live_cold_boot_graph_and_fail_closed() {
    let tmp = TempDir::new("graph");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    // Store a realistic ColdBootSpec -> ImageIndex -> Data blobs graph WITHOUT registering it
    // in ManifestRegistry (so ONLY the live job in rvisor-infra-log roots it).
    let (data_a, _) = store.put_data(b"rootfs-elf-binary-bytes-A").unwrap();
    let (data_b, _) = store.put_data(b"rootfs-config-bytes-B").unwrap();
    let image_env = IndexEnvelope::new(
        IndexKind::ImageIndex,
        vec![data_a, data_b],
        b"RVIM".to_vec(),
    );
    let (image_id, _) = store.put_index(&image_env).unwrap();
    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/app".into()],
        env: vec!["PATH=/bin".into()],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (orphan_id, _) = store.put_data(b"unreferenced-orphan-blob").unwrap();

    // Start a real rvisor-infra-log server on 127.0.0.1:0.
    let term = LeaderTerm(1);
    let shard_log = ShardLog::in_memory(0, term);
    let shared_log = SharedShardLog::new(shard_log);
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).unwrap();
    let log_addr = log_server.local_addr();

    let mut log_client = LogClient::connect(log_addr, Duration::from_secs(5)).unwrap();
    let create_outcome = log_client
        .append_create(Some(term), cold_boot_create_req(spec_id, 1, 1_000), 1_000)
        .unwrap()
        .expect("append_create");
    let job_id = create_outcome.job_id;

    // Place clock well past grace G relative to real filesystem mtimes.
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());
    let gc_cfg = GcConfig::new(100, 100, 100, 1_000).unwrap();

    // 1. In-process ShardLogLiveRootSource protects spec + image + data_a + data_b, deletes orphan.
    let in_proc_gc = GarbageCollector::new(
        gc_cfg.clone(),
        Arc::clone(&registry),
        store.clone(),
        Arc::new(ShardLogLiveRootSource::single(shared_log.clone())),
        vol_roots.clone(),
        clock.clone(),
    )
    .unwrap();
    let report = in_proc_gc.collect().unwrap();
    assert_eq!(report.root_count, 1);
    assert_eq!(report.marked_count, 4);
    assert_eq!(report.deleted_count, 1);
    assert!(report.dangling_refs.is_empty());
    assert!(store.head(&orphan_id).unwrap().is_none());
    for live in [spec_id, image_id, data_a, data_b] {
        assert!(
            store.head(&live).unwrap().is_some(),
            "live blob {live:?} must survive"
        );
    }

    // 2. Remote RPC LogClientLiveRootSource also protects the entire graph over TCP.
    let (orphan_2, _) = store.put_data(b"second-orphan").unwrap();
    let rpc_gc = GarbageCollector::new(
        gc_cfg,
        Arc::clone(&registry),
        store.clone(),
        Arc::new(LogClientLiveRootSource::single(log_addr.to_string())),
        vol_roots,
        clock.clone(),
    )
    .unwrap();
    let report2 = rpc_gc.collect().unwrap();
    assert_eq!(report2.root_count, 1);
    assert_eq!(report2.marked_count, 4);
    assert_eq!(report2.deleted_count, 1);
    assert!(store.head(&orphan_2).unwrap().is_none());

    // 3. Place and exit the job -> live roots become empty -> GC reclaims spec + image + data!
    let placement = PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0);
    log_client
        .append_placement(term, placement)
        .unwrap()
        .expect("append_placement");
    let exit_rec = ExitRecord {
        record_version: RECORD_VERSION,
        job_id,
        reason: ExitReason::Exited,
        worker_id: 1,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 2_000,
    };
    log_client
        .append_exit(term, exit_rec)
        .unwrap()
        .expect("append_exit");

    let report3 = rpc_gc.collect().unwrap();
    assert_eq!(report3.root_count, 0);
    assert_eq!(report3.deleted_count, 4);
    for reclaimed in [spec_id, image_id, data_a, data_b] {
        assert!(store.head(&reclaimed).unwrap().is_none());
    }

    // 4. Stop LogServer -> LogClientLiveRootSource MUST fail closed and delete zero blobs.
    let (protected_on_outage, _) = store.put_data(b"must-survive-log-outage").unwrap();
    log_server.shutdown();
    let err = rpc_gc.collect().unwrap_err();
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "expected fail-closed RootSource error, got {err:?}"
    );
    assert!(store.head(&protected_on_outage).unwrap().is_some());
}

#[test]
fn real_registry_binary_stays_alive_on_null_stdin_and_queries_log_addr() {
    let tmp = TempDir::new("bin");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("registry.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let (live_data, _) = store.put_data(b"live-job-payload").unwrap();
    let spec = ColdBootSpec {
        image: live_data,
        argv: vec!["/bin/true".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (orphan_id, orphan_meta) = store.put_data(b"orphan-to-reclaim").unwrap();

    // Start a real rvisor-infra-log server with one live job referencing spec_id.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log).unwrap();
    let log_addr = log_server.local_addr();
    let mut log_client = LogClient::connect(log_addr, Duration::from_secs(5)).unwrap();
    log_client
        .append_create(Some(term), cold_boot_create_req(spec_id, 2, 1_000), 1_000)
        .unwrap()
        .expect("append_create");

    // Wait deterministically until wall clock strictly exceeds orphan_meta.last_written_unix_ms
    // + grace (50 ms) + margin (50 ms), avoiding races with coarse filesystem mtime ticks.
    let target_unix_ms = orphan_meta.last_written_unix_ms.saturating_add(100);
    loop {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if now_ms > target_unix_ms {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    // Spawn the REAL rvisor-infra-registry binary with Stdio::null() stdin (matching local.rs).
    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let mut child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--log-addr",
            &log_addr.to_string(),
            "--freshness-ms",
            "10",
            "--max-commit-ms",
            "10",
            "--clock-slack-ms",
            "10",
            "--grace-ms",
            "50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-registry");

    let stdout = child.stdout.take().expect("piped stdout");
    let mut guard = ChildGuard(child);

    // Confirm stdout emits `listening=<addr>` and --addr-file matches.
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let announced = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout must start with listening=");
    let bound: SocketAddr = announced.parse().expect("valid SocketAddr");

    let deadline = Instant::now() + Duration::from_secs(5);
    let file_addr = loop {
        if let Ok(s) = fs::read_to_string(&addr_file)
            && !s.trim().is_empty()
        {
            break s.trim().to_owned();
        }
        assert!(Instant::now() < deadline, "timed out waiting for addr_file");
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(file_addr, bound.to_string());
    assert!(
        guard.0.try_wait().unwrap().is_none(),
        "rvisor-infra-registry must remain alive with Stdio::null() stdin"
    );

    let (code, body) = http_request(bound, "GET", "/healthz", "");
    assert_eq!(code, 200, "healthz body: {body}");

    let (gc_code, gc_body) = http_request(bound, "POST", "/v1/gc/run", "");
    assert_eq!(gc_code, 200, "gc body: {gc_body}");
    assert!(
        gc_body.contains("\"root_count\":1") && gc_body.contains("\"deleted_count\":1"),
        "expected 1 live root from log and 1 orphan deleted, got: {gc_body}"
    );
    assert!(store.head(&spec_id).unwrap().is_some());
    assert!(store.head(&live_data).unwrap().is_some());
    assert!(store.head(&orphan_id).unwrap().is_none());

    log_server.shutdown();
}

/// Helper: write a realistic 3-blob snapshot closure (`SnapshotManifest -> ExtentTree -> Data`)
/// directly to `store` without registering it in `ManifestRegistry`.
fn put_snapshot_closure(
    store: &LocalDirStore,
    page_bytes: &[u8],
    label: &[u8],
) -> (
    rvisor_blob::BlobId,
    rvisor_blob::BlobId,
    rvisor_blob::BlobId,
) {
    let (page_id, _) = store.put_data(page_bytes).unwrap();
    let tree_env = IndexEnvelope::new(IndexKind::ExtentTreeNode, vec![page_id], label.to_vec());
    let (tree_id, _) = store.put_index(&tree_env).unwrap();
    let manifest_env = IndexEnvelope::new(IndexKind::Manifest, vec![tree_id], label.to_vec());
    let (manifest_id, _) = store.put_index(&manifest_env).unwrap();
    (manifest_id, tree_id, page_id)
}

/// Issue #402: Stopped-job (`ExitReason::Moved` with `last_snapshot`) and tenant-owned snapshot
/// manifests reported by `rvisor-infra-log` survive both in-process `ShardLogLiveRootSource` and
/// remote `LogClientLiveRootSource` mark-and-sweep, and are reclaimed after `remove_manifest_owner`
/// plus the GC grace period (while failing closed if the log shard is unreachable).
#[test]
fn stopped_job_and_owner_snapshot_manifests_survive_gc_and_reclaim_on_owner_removal() {
    let tmp = TempDir::new("snap-roots-402");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    // Cold-boot graphs for two jobs (should be reclaimed once the jobs exit/stop).
    let (img_data_1, _) = store.put_data(b"job1-cold-boot-rootfs-data").unwrap();
    let (img_1, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![img_data_1],
            b"RVIM-1".to_vec(),
        ))
        .unwrap();
    let (spec_1, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_1,
            argv: vec!["/bin/worker-1".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    let (img_data_2, _) = store.put_data(b"job2-cold-boot-rootfs-data").unwrap();
    let (img_2, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::ImageIndex,
            vec![img_data_2],
            b"RVIM-2".to_vec(),
        ))
        .unwrap();
    let (spec_2, _) = store
        .put_cold_boot_spec(&ColdBootSpec {
            image: img_2,
            argv: vec!["/bin/worker-2".into()],
            env: vec![],
            tty: false,
            options: Default::default(),
        })
        .unwrap();

    // Two unregistered snapshot closures (protected ONLY via rvisor-infra-log #402 roots).
    let (stop_manifest, stop_tree, stop_page) =
        put_snapshot_closure(&store, b"stopped-job-dirty-memory-page", b"STOP-SNAP");
    let (fork_manifest, fork_tree, fork_page) =
        put_snapshot_closure(&store, b"fork-template-dirty-memory-page", b"FORK-SNAP");
    let (orphan_id, _) = store.put_data(b"unreferenced-orphan-402").unwrap();

    // Start a real rvisor-infra-log server on 127.0.0.1:0.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).unwrap();
    let log_addr = log_server.local_addr();
    let mut log_client = LogClient::connect(log_addr, Duration::from_secs(5)).unwrap();

    // Job 1: created, placed, commits stop snapshot (owner recorded), then stops (ExitReason::Moved).
    let job1 = log_client
        .append_create(Some(term), cold_boot_create_req(spec_1, 10, 1_000), 1_000)
        .unwrap()
        .expect("create job1")
        .job_id;
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job1, 1, Attempt(1), PlacementEpoch(1), 1, 0),
        )
        .unwrap()
        .expect("place job1");
    log_client
        .record_manifest_owner(job1, stop_manifest.digest)
        .unwrap()
        .expect("record stop_manifest owner");
    log_client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job1,
                reason: ExitReason::Moved,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
            },
        )
        .unwrap()
        .expect("stop job1");
    assert_eq!(
        log_client.query_job(job1).unwrap().last_snapshot,
        Some(stop_manifest.digest)
    );

    // Job 2: created, placed, commits fork-template snapshot (owner recorded), then exits normally.
    let job2 = log_client
        .append_create(Some(term), cold_boot_create_req(spec_2, 11, 1_000), 1_000)
        .unwrap()
        .expect("create job2")
        .job_id;
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job2, 2, Attempt(1), PlacementEpoch(1), 1, 0),
        )
        .unwrap()
        .expect("place job2");
    log_client
        .record_manifest_owner(job2, fork_manifest.digest)
        .unwrap()
        .expect("record fork_manifest owner");
    log_client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job2,
                reason: ExitReason::Exited,
                worker_id: 2,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_500,
            },
        )
        .unwrap()
        .expect("exit job2");

    // Advance manual clock well past grace G relative to real filesystem mtimes.
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());
    let gc_cfg = GcConfig::new(100, 100, 100, 1_000).unwrap();

    // 1. In-process ShardLogLiveRootSource: both snapshot closures survive; exited specs + orphan deleted.
    let in_proc_gc = GarbageCollector::new(
        gc_cfg.clone(),
        Arc::clone(&registry),
        store.clone(),
        Arc::new(ShardLogLiveRootSource::single(shared_log.clone())),
        vol_roots.clone(),
        clock.clone(),
    )
    .unwrap();
    let report1 = in_proc_gc.collect().unwrap();
    assert_eq!(report1.root_count, 2);
    assert_eq!(report1.marked_count, 6);
    assert_eq!(report1.deleted_count, 7);
    assert!(report1.dangling_refs.is_empty());
    for live in [
        stop_manifest,
        stop_tree,
        stop_page,
        fork_manifest,
        fork_tree,
        fork_page,
    ] {
        assert!(
            store.head(&live).unwrap().is_some(),
            "snapshot closure blob {live:?} must survive mark-and-sweep"
        );
    }
    for dead in [
        spec_1, img_1, img_data_1, spec_2, img_2, img_data_2, orphan_id,
    ] {
        assert!(
            store.head(&dead).unwrap().is_none(),
            "unrooted blob {dead:?} should have been reclaimed"
        );
    }

    // 2. Remote TCP LogClientLiveRootSource: also protects both snapshot closures over RPC.
    let (orphan_2, _) = store.put_data(b"second-orphan-402").unwrap();
    let rpc_gc = GarbageCollector::new(
        gc_cfg,
        Arc::clone(&registry),
        store.clone(),
        Arc::new(LogClientLiveRootSource::single(log_addr.to_string())),
        vol_roots,
        clock.clone(),
    )
    .unwrap();
    let report2 = rpc_gc.collect().unwrap();
    assert_eq!(report2.root_count, 2);
    assert_eq!(report2.marked_count, 6);
    assert_eq!(report2.deleted_count, 1);
    assert!(store.head(&orphan_2).unwrap().is_none());

    // 3. Remove stop_manifest ownership (tenant 7): clears last_snapshot and lets GC reclaim its 3 blobs,
    //    while fork_manifest's 3 blobs remain protected.
    assert!(
        log_client
            .remove_manifest_owner(7, stop_manifest.digest)
            .unwrap()
            .expect("remove stop_manifest owner")
    );
    assert_eq!(log_client.query_job(job1).unwrap().last_snapshot, None);

    let report3 = rpc_gc.collect().unwrap();
    assert_eq!(report3.root_count, 1);
    assert_eq!(report3.marked_count, 3);
    assert_eq!(report3.deleted_count, 3);
    for reclaimed in [stop_manifest, stop_tree, stop_page] {
        assert!(
            store.head(&reclaimed).unwrap().is_none(),
            "deleted stop snapshot blob {reclaimed:?} must be reclaimed"
        );
    }
    for live in [fork_manifest, fork_tree, fork_page] {
        assert!(
            store.head(&live).unwrap().is_some(),
            "still-owned fork snapshot blob {live:?} must survive"
        );
    }

    // 4. Grace-period safety: a newly written snapshot blob whose owner record hasn't committed yet
    //    is protected while within grace G, then reclaimed once clock passes mtime + G.
    let (unowned_recent, recent_meta) = store.put_data(b"in-flight-unowned-snapshot-blob").unwrap();
    let within_grace_clock = Arc::new(ManualClock::new(recent_meta.last_written_unix_ms + 500));
    let grace_gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&registry),
        store.clone(),
        Arc::new(LogClientLiveRootSource::single(log_addr.to_string())),
        Arc::new(InMemoryVolumeRootSource::new()),
        within_grace_clock,
    )
    .unwrap();
    let report_grace = grace_gc.collect().unwrap();
    assert_eq!(report_grace.deleted_count, 0);
    assert!(store.head(&unowned_recent).unwrap().is_some());

    // Now remove fork_manifest ownership and run GC with clock past grace G -> all remaining blobs reclaimed.
    assert!(
        log_client
            .remove_manifest_owner(7, fork_manifest.digest)
            .unwrap()
            .expect("remove fork_manifest owner")
    );
    let report4 = rpc_gc.collect().unwrap();
    assert_eq!(report4.root_count, 0);
    assert_eq!(report4.deleted_count, 4);
    for reclaimed in [fork_manifest, fork_tree, fork_page, unowned_recent] {
        assert!(store.head(&reclaimed).unwrap().is_none());
    }

    // 5. Fail-closed: if the log server goes down while an owned snapshot exists, GC aborts and deletes 0 blobs.
    let (protected_manifest, _, protected_page) =
        put_snapshot_closure(&store, b"protected-during-outage", b"OUTAGE");
    log_client
        .record_manifest_owner(job1, protected_manifest.digest)
        .unwrap()
        .expect("re-record owner");
    log_server.shutdown();

    let err = rpc_gc.collect().unwrap_err();
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "expected fail-closed RootSource error, got {err:?}"
    );
    assert!(store.head(&protected_manifest).unwrap().is_some());
    assert!(store.head(&protected_page).unwrap().is_some());
}

/// Issue #402 end-to-end against the real `rvisor-infra-registry` HTTP daemon (`POST /v1/gc/run`)
/// configured with `--log-addr`: owned/stopped snapshot manifests survive HTTP GC and are reclaimed
/// once `remove_manifest_owner` drops the owner record.
#[test]
fn real_registry_binary_protects_stopped_and_owned_snapshots_over_log_addr() {
    let tmp = TempDir::new("bin-snap-402");
    let blob_dir = tmp.path().join("blobs");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("registry.addr");

    let store = LocalDirStore::open(&blob_dir).unwrap();
    let (stop_manifest, stop_tree, stop_page) =
        put_snapshot_closure(&store, b"bin-stopped-job-page", b"BIN-STOP");
    let (fork_manifest, fork_tree, fork_page) =
        put_snapshot_closure(&store, b"bin-fork-template-page", b"BIN-FORK");
    let (orphan_id, orphan_meta) = store.put_data(b"bin-orphan-to-sweep").unwrap();

    // Start a real rvisor-infra-log server with one stopped job (ExitReason::Moved) and one
    // exited job with an owned fork-template snapshot.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log).unwrap();
    let log_addr = log_server.local_addr();
    let mut log_client = LogClient::connect(log_addr, Duration::from_secs(5)).unwrap();

    let dummy_spec = ColdBootSpec {
        image: stop_page,
        argv: vec!["/bin/true".into()],
        env: vec![],
        tty: false,
        options: Default::default(),
    };
    let (dummy_spec_id, dummy_spec_meta) = store.put_cold_boot_spec(&dummy_spec).unwrap();

    let job1 = log_client
        .append_create(
            Some(term),
            cold_boot_create_req(dummy_spec_id, 20, 1_000),
            1_000,
        )
        .unwrap()
        .expect("create job1")
        .job_id;
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job1, 1, Attempt(1), PlacementEpoch(1), 1, 0),
        )
        .unwrap()
        .expect("place job1");
    log_client
        .record_manifest_owner(job1, stop_manifest.digest)
        .unwrap()
        .expect("record stop_manifest");
    log_client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job1,
                reason: ExitReason::Moved,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
            },
        )
        .unwrap()
        .expect("stop job1");

    let job2 = log_client
        .append_create(
            Some(term),
            cold_boot_create_req(dummy_spec_id, 21, 1_000),
            1_000,
        )
        .unwrap()
        .expect("create job2")
        .job_id;
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job2, 2, Attempt(1), PlacementEpoch(1), 1, 0),
        )
        .unwrap()
        .expect("place job2");
    log_client
        .record_manifest_owner(job2, fork_manifest.digest)
        .unwrap()
        .expect("record fork_manifest");
    log_client
        .append_exit(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job2,
                reason: ExitReason::Exited,
                worker_id: 2,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_500,
            },
        )
        .unwrap()
        .expect("exit job2");

    // Wait deterministically until wall clock strictly exceeds the latest written blob's mtime + grace.
    let target_unix_ms = orphan_meta
        .last_written_unix_ms
        .max(dummy_spec_meta.last_written_unix_ms)
        .saturating_add(200);
    loop {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        if now_ms > target_unix_ms {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }

    let bin = env!("CARGO_BIN_EXE_rvisor-infra-registry");
    let mut child = Command::new(bin)
        .args([
            "--listen",
            "127.0.0.1:0",
            "--blob-dir",
            blob_dir.to_str().unwrap(),
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--addr-file",
            addr_file.to_str().unwrap(),
            "--log-addr",
            &log_addr.to_string(),
            "--freshness-ms",
            "10",
            "--max-commit-ms",
            "10",
            "--clock-slack-ms",
            "10",
            "--grace-ms",
            "50",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .expect("spawn rvisor-infra-registry");

    let stdout = child.stdout.take().expect("piped stdout");
    let _guard = ChildGuard(child);

    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    reader.read_line(&mut line).expect("read listening line");
    let bound: SocketAddr = line
        .trim()
        .strip_prefix("listening=")
        .expect("stdout listening=")
        .parse()
        .expect("valid SocketAddr");

    // First GC run: both stopped-job and fork-template snapshot closures survive; orphan + exited dummy_spec deleted.
    let (gc1_code, gc1_body) = http_request(bound, "POST", "/v1/gc/run", "");
    assert_eq!(gc1_code, 200, "gc1 body: {gc1_body}");
    assert!(
        gc1_body.contains("\"root_count\":2")
            && gc1_body.contains("\"marked_count\":6")
            && gc1_body.contains("\"deleted_count\":2"),
        "expected 2 snapshot roots (6 marked) and 2 deleted (orphan + exited spec), got: {gc1_body}"
    );
    for live in [
        stop_manifest,
        stop_tree,
        stop_page,
        fork_manifest,
        fork_tree,
        fork_page,
    ] {
        assert!(store.head(&live).unwrap().is_some());
    }
    assert!(store.head(&orphan_id).unwrap().is_none());
    assert!(store.head(&dummy_spec_id).unwrap().is_none());

    // Remove stop_manifest ownership -> second GC run reclaims stop_manifest's 3 blobs, keeps fork_manifest.
    assert!(
        log_client
            .remove_manifest_owner(7, stop_manifest.digest)
            .unwrap()
            .expect("remove_manifest_owner")
    );
    let (gc2_code, gc2_body) = http_request(bound, "POST", "/v1/gc/run", "");
    assert_eq!(gc2_code, 200, "gc2 body: {gc2_body}");
    assert!(
        gc2_body.contains("\"root_count\":1")
            && gc2_body.contains("\"marked_count\":3")
            && gc2_body.contains("\"deleted_count\":3"),
        "expected 1 remaining root (3 marked) and 3 stop-snapshot blobs deleted, got: {gc2_body}"
    );
    for reclaimed in [stop_manifest, stop_tree, stop_page] {
        assert!(store.head(&reclaimed).unwrap().is_none());
    }
    for live in [fork_manifest, fork_tree, fork_page] {
        assert!(store.head(&live).unwrap().is_some());
    }

    log_server.shutdown();
}
