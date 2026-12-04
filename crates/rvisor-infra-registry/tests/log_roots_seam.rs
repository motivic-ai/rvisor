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

use rvisor_blob::{BlobId, BlobStore, ColdBootSpec, IndexEnvelope, IndexKind, LocalDirStore};
use rvisor_infra_log::{
    LiveJobRoot, LogClient, LogMtlsConfig, LogPeerRole, LogServer, ShardLog, SharedShardLog,
};
use rvisor_infra_registry::{
    DEFAULT_LOG_TLS_SERVER_NAME, GarbageCollector, GcConfig, InMemoryVolumeRootSource,
    LiveRootSource, LogClientLiveRootSource, ManifestRegistry, ManualClock, RegistryError,
    ShardLogLiveRootSource, build_log_client_tls, load_svid_from_pem_files,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, RotatingSvidStore,
    SvidId, SvidPemPaths, SvidRole, TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::{
    AffinityHint, Attempt, BlobTag, CreateFlags, CreateMode, ExitReason, ExitRecord,
    JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, LeaderTerm, PlacementEpoch,
    PlacementRecord, PreemptionOutcome, RECORD_VERSION,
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
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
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
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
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
    let placement =
        PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000);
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
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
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
            PlacementRecord::assigned(job1, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap()
        .expect("place job1");
    log_client
        .record_manifest_owner(job1, stop_manifest.digest, 1)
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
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
            PlacementRecord::assigned(job2, 2, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap()
        .expect("place job2");
    log_client
        .record_manifest_owner(job2, fork_manifest.digest, 1)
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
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
        .record_manifest_owner(job1, protected_manifest.digest, 1)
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
            PlacementRecord::assigned(job1, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap()
        .expect("place job1");
    log_client
        .record_manifest_owner(job1, stop_manifest.digest, 1)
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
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
            PlacementRecord::assigned(job2, 2, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap()
        .expect("place job2");
    log_client
        .record_manifest_owner(job2, fork_manifest.digest, 1)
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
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

struct BuildReceiptGraph {
    receipt_id: BlobId,
    image_id: BlobId,
    image_data_id: BlobId,
    build_index_id: BlobId,
    min_written_unix_ms: u64,
    max_written_unix_ms: u64,
}

impl BuildReceiptGraph {
    fn all_blobs(&self) -> [BlobId; 4] {
        [
            self.receipt_id,
            self.image_id,
            self.image_data_id,
            self.build_index_id,
        ]
    }
}

/// Helper: store a realistic `RVBR` build receipt graph (`receipt -> [image_index -> [data],
/// build_index]`) using hand-built `IndexEnvelope`s (since `rvisor-infra-registry` does not
/// depend on `rvisor-image`), without registering it in `ManifestRegistry`.
fn put_build_receipt_graph(store: &LocalDirStore, label: &str) -> BuildReceiptGraph {
    let (image_data_id, data_meta) = store
        .put_data(format!("image-rootfs-payload-{label}").as_bytes())
        .unwrap();
    let image_env = IndexEnvelope::new(
        IndexKind::ImageIndex,
        vec![image_data_id],
        format!("RVIM-{label}").into_bytes(),
    );
    let (image_id, image_meta) = store.put_index(&image_env).unwrap();

    let build_index_env = IndexEnvelope::new(
        IndexKind::BuildIndex,
        vec![],
        format!("RVBI-{label}").into_bytes(),
    );
    let (build_index_id, build_index_meta) = store.put_index(&build_index_env).unwrap();

    // Matches `rvisor_image::ImageBuildReceipt` v1 payload layout (`RVBR` + version + 3x u32).
    let mut receipt_payload = Vec::with_capacity(18);
    receipt_payload.extend_from_slice(b"RVBR");
    receipt_payload.extend_from_slice(&1u16.to_le_bytes());
    receipt_payload.extend_from_slice(&1u32.to_le_bytes());
    receipt_payload.extend_from_slice(&2u32.to_le_bytes());
    receipt_payload.extend_from_slice(&2u32.to_le_bytes());
    let receipt_env = IndexEnvelope::new(
        IndexKind::BuildIndex,
        vec![image_id, build_index_id],
        receipt_payload,
    );
    let (receipt_id, receipt_meta) = store.put_index(&receipt_env).unwrap();

    let metas = [
        data_meta.last_written_unix_ms,
        image_meta.last_written_unix_ms,
        build_index_meta.last_written_unix_ms,
        receipt_meta.last_written_unix_ms,
    ];
    let min_written_unix_ms = metas.into_iter().min().unwrap();
    let max_written_unix_ms = metas.into_iter().max().unwrap();

    BuildReceiptGraph {
        receipt_id,
        image_id,
        image_data_id,
        build_index_id,
        min_written_unix_ms,
        max_written_unix_ms,
    }
}

fn image_build_create_req(spec_id: Option<BlobId>, req_seq: u64, now_ms: u64) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: spec_id.map_or(BlobTag(0), |id| id.tag),
        kind: JobKind::ImageBuild,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_seq as u8; 16],
        manifest_digest: [0u8; 32],
        spec_digest: spec_id.map_or([0u8; 32], |id| id.digest),
        cpu_millis: 1000,
        memory_mib: 256,
        deadline_unix_ms: now_ms + 60_000,
        flags: CreateFlags(0),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

fn image_build_resume_req(
    job_id: JobId,
    manifest: BlobId,
    req_seq: u64,
    now_ms: u64,
) -> JobCreateRequest {
    JobCreateRequest {
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        record_version: RECORD_VERSION,
        blob_tag: manifest.tag,
        kind: JobKind::ImageBuild,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 7,
        request_id: [req_seq as u8; 16],
        manifest_digest: manifest.digest,
        spec_digest: [0u8; 32],
        cpu_millis: 1000,
        memory_mib: 256,
        deadline_unix_ms: now_ms + 60_000,
        flags: CreateFlags::new(
            CreateMode::Resume,
            JobTier::OnDemand,
            PreemptionOutcome::Terminate,
            false,
        ),
        policy_id: 0,
        affinity_hint: AffinityHint::default(),
        job_id,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 0,
        mesh_ids: [0; 4],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    }
}

/// Issue #1477: A finished image build's `RVBR` receipt graph (`receipt -> [image_index -> data,
/// build_index]`) recorded via `append_exit_with_result` survives `ShardLogLiveRootSource` mark
/// and collect while an unreferenced blob of the same age (and the exited build's spec) is swept.
#[test]
fn finished_image_build_receipt_graph_survives_gc_via_shard_log() {
    let tmp = TempDir::new("build-receipt-shard-1477");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    let (build_spec_id, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Spec,
            vec![],
            b"RVBS-spec".to_vec(),
        ))
        .unwrap();
    let graph = put_build_receipt_graph(&store, "finished-build");
    let (orphan_id, _) = store.put_data(b"unreferenced-orphan-same-age").unwrap();

    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let job_id = shared_log
        .append_create(
            Some(term),
            image_build_create_req(Some(build_spec_id), 30, 1_000),
            1_000,
        )
        .unwrap()
        .job_id;
    shared_log
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap();
    shared_log
        .append_exit_with_result(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(graph.receipt_id),
        )
        .unwrap();

    let future_ms = graph.max_written_unix_ms.saturating_add(10_000_000);
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let vol_roots = Arc::new(InMemoryVolumeRootSource::new());
    let gc_cfg = GcConfig::new(100, 100, 100, 1_000).unwrap();

    let gc = GarbageCollector::new(
        gc_cfg,
        Arc::clone(&registry),
        store.clone(),
        Arc::new(ShardLogLiveRootSource::single(shared_log)),
        vol_roots,
        clock,
    )
    .unwrap();

    let mark = gc.mark().unwrap();
    assert_eq!(mark.root_count, 1);
    assert_eq!(mark.marked.len(), 4);
    assert!(mark.dangling_refs.is_empty());
    for blob in graph.all_blobs() {
        assert!(
            mark.marked.contains(&blob),
            "receipt graph blob {blob:?} must be marked"
        );
    }

    let report = gc.collect().unwrap();
    assert_eq!(report.root_count, 1);
    assert_eq!(report.marked_count, 4);
    assert_eq!(report.deleted_count, 2);
    assert!(report.dangling_refs.is_empty());
    for blob in graph.all_blobs() {
        assert!(
            store.head(&blob).unwrap().is_some(),
            "receipt graph blob {blob:?} must survive GC"
        );
    }
    assert!(
        store.head(&orphan_id).unwrap().is_none(),
        "unrelated orphan blob of the same age must be collected"
    );
    assert!(
        store.head(&build_spec_id).unwrap().is_none(),
        "exited build job spec must be collected"
    );
}

/// Issue #1477: A job whose `LiveJobRoot` carries `result_blob` with `manifest_blob: None` and
/// `spec_blob: None` (an exited job that never had a manifest or spec root) still protects its
/// entire receipt graph from GC.
#[test]
fn result_root_alone_without_manifest_or_spec_survives_gc() {
    let tmp = TempDir::new("result-alone-1477");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    let graph = put_build_receipt_graph(&store, "result-only");
    let (orphan_id, _) = store.put_data(b"unreferenced-orphan-result-only").unwrap();

    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    // Create a job with neither manifest_digest nor spec_digest, place it, and exit with result.
    let job_id = shared_log
        .append_create(Some(term), image_build_create_req(None, 31, 1_000), 1_000)
        .unwrap()
        .job_id;
    shared_log
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap();
    shared_log
        .append_exit_with_result(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(graph.receipt_id),
        )
        .unwrap();

    assert_eq!(
        shared_log.live_job_roots(),
        vec![LiveJobRoot {
            job_id,
            manifest_blob: None,
            spec_blob: None,
            result_blob: Some(graph.receipt_id),
        }]
    );

    let root_source = Arc::new(ShardLogLiveRootSource::single(shared_log));
    assert_eq!(
        root_source.live_job_roots().unwrap(),
        vec![graph.receipt_id]
    );

    let future_ms = graph.max_written_unix_ms.saturating_add(10_000_000);
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&registry),
        store.clone(),
        root_source,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock,
    )
    .unwrap();

    let report = gc.collect().unwrap();
    assert_eq!(report.root_count, 1);
    assert_eq!(report.marked_count, 4);
    assert_eq!(report.deleted_count, 1);
    assert!(report.dangling_refs.is_empty());
    for blob in graph.all_blobs() {
        assert!(
            store.head(&blob).unwrap().is_some(),
            "result-only graph blob {blob:?} must survive GC"
        );
    }
    assert!(store.head(&orphan_id).unwrap().is_none());
}

/// Issue #1477: Over TCP (`LogClientLiveRootSource` against a live `LogServer`), the
/// `result_blob` graph of a build's exit survives GC, fails closed if the log server stops, and
/// is collected once a resume clears `result_blob` and the GC grace period elapses. The first
/// exit is a stop, the only exit the log resumes.
#[test]
fn log_client_protects_result_root_graph_over_tcp_and_reclaims_after_resume() {
    let tmp = TempDir::new("result-rpc-1477");
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let reg_dir = tmp.path().join("registry");

    let graph = put_build_receipt_graph(&store, "rpc-build");
    let (orphan_id, _) = store.put_data(b"unreferenced-orphan-rpc-1477").unwrap();

    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let mut log_server = LogServer::bind("127.0.0.1:0", shared_log).unwrap();
    let log_addr = log_server.local_addr();
    let mut log_client = LogClient::connect(log_addr, Duration::from_secs(5)).unwrap();

    let job_id = log_client
        .append_create(Some(term), image_build_create_req(None, 32, 1_000), 1_000)
        .unwrap()
        .expect("append_create")
        .job_id;
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(1), PlacementEpoch(1), 1, 0, 1_000),
        )
        .unwrap()
        .expect("append_placement");
    log_client
        .append_exit_with_result(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Moved,
                worker_id: 1,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(graph.receipt_id),
        )
        .unwrap()
        .expect("append_exit_with_result");

    assert_eq!(
        log_client.live_job_roots().unwrap(),
        vec![LiveJobRoot {
            job_id,
            manifest_blob: None,
            spec_blob: None,
            result_blob: Some(graph.receipt_id),
        }]
    );

    let future_ms = graph.max_written_unix_ms.saturating_add(10_000_000);
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(ManifestRegistry::open_with_clock(&reg_dir, clock.clone()).unwrap());
    let gc_cfg = GcConfig::new(100, 100, 100, 1_000).unwrap();
    let rpc_gc = GarbageCollector::new(
        gc_cfg,
        Arc::clone(&registry),
        store.clone(),
        Arc::new(LogClientLiveRootSource::single(log_addr.to_string())),
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap();

    // 1. Over TCP, LogClientLiveRootSource protects the entire receipt graph and collects orphan.
    let report1 = rpc_gc.collect().unwrap();
    assert_eq!(report1.root_count, 1);
    assert_eq!(report1.marked_count, 4);
    assert_eq!(report1.deleted_count, 1);
    assert!(report1.dangling_refs.is_empty());
    for blob in graph.all_blobs() {
        assert!(
            store.head(&blob).unwrap().is_some(),
            "receipt graph blob {blob:?} must survive TCP GC"
        );
    }
    assert!(store.head(&orphan_id).unwrap().is_none());

    // 2. Resuming the job clears `result` in the shard log.
    let (manifest, _) = store
        .put_index(&IndexEnvelope::new(
            IndexKind::Manifest,
            vec![],
            b"resume".to_vec(),
        ))
        .unwrap();
    log_client
        .append_create(
            Some(term),
            image_build_resume_req(job_id, manifest, 33, 3_000),
            3_000,
        )
        .unwrap()
        .expect("resume job");
    assert_eq!(log_client.query_job(job_id).unwrap().result, None);
    assert_eq!(
        log_client.live_job_roots().unwrap(),
        vec![LiveJobRoot {
            job_id,
            manifest_blob: Some(manifest),
            spec_blob: None,
            result_blob: None,
        }]
    );

    // 3. Within the grace period after release, all 4 blobs stay protected as fresh.
    clock.set(graph.min_written_unix_ms.saturating_add(500));
    let report_within_grace = rpc_gc.collect().unwrap();
    assert_eq!(report_within_grace.root_count, 1);
    assert_eq!(report_within_grace.marked_count, 1);
    assert_eq!(report_within_grace.deleted_count, 0);
    assert_eq!(report_within_grace.skipped_fresh_count, 4);
    for blob in graph.all_blobs() {
        assert!(store.head(&blob).unwrap().is_some());
    }

    // 4. Once the grace period elapses, the entire released receipt graph is collected.
    clock.set(future_ms);
    let report_reclaimed = rpc_gc.collect().unwrap();
    assert_eq!(report_reclaimed.root_count, 1);
    assert_eq!(report_reclaimed.marked_count, 1);
    assert_eq!(report_reclaimed.deleted_count, 4);
    assert!(store.head(&manifest).unwrap().is_some());
    for blob in graph.all_blobs() {
        assert!(
            store.head(&blob).unwrap().is_none(),
            "released receipt graph blob {blob:?} must be collected after grace"
        );
    }

    // 5. Fail-closed: if the log server stops while a result root is recorded, GC aborts and
    //    deletes zero blobs.
    let protected = put_build_receipt_graph(&store, "rpc-outage");
    log_client
        .append_placement(
            term,
            PlacementRecord::assigned(job_id, 1, Attempt(2), PlacementEpoch(2), 1, 0, 1_000),
        )
        .unwrap()
        .expect("place resumed job");
    log_client
        .append_exit_with_result(
            term,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 1,
                epoch: PlacementEpoch(2),
                attempt: Attempt(2),
                exit_code: 0,
                exited_at_unix_ms: 4_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(protected.receipt_id),
        )
        .unwrap()
        .expect("exit resumed job with result");
    log_server.shutdown();

    clock.set(protected.max_written_unix_ms.saturating_add(10_000_000));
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
    for blob in protected.all_blobs() {
        assert!(
            store.head(&blob).unwrap().is_some(),
            "result graph blob {blob:?} must survive log outage"
        );
    }
}

fn load_test_registry_svid_material(
    dir: &Path,
    auth: &TwoLoopAuthority,
    trust_domain: &str,
    region: &str,
    now: i64,
) -> rvisor_infra_registry::RegistrySvidPemMaterial {
    let reg_id = SvidId::from_role(trust_domain, &SvidRole::api(region, "registry-1"))
        .expect("registry SVID ID");
    let reg_leaf = auth
        .issue_leaf(&reg_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue registry leaf");
    let paths = SvidPemPaths::new(
        dir.join("registry.crt.pem"),
        dir.join("registry.key.pem"),
        dir.join("bundle.pem"),
        trust_domain,
    );
    let bundle = auth.trust_bundle_store().current();
    write_svid_pem_files(&paths, &reg_leaf, &bundle).expect("write registry PEM files");
    load_svid_from_pem_files(
        &paths.cert_chain,
        &paths.private_key,
        &paths.trust_bundle,
        trust_domain,
    )
    .expect("load registry SVID PEM material")
}

fn start_mtls_log_server(
    auth: &TwoLoopAuthority,
    trust_domain: &str,
    region: &str,
    shard_name: &str,
    node_name: &str,
    shared_log: SharedShardLog,
    now: i64,
) -> LogServer {
    let svid_id = SvidId::from_role(trust_domain, &SvidRole::log(region, shard_name, node_name))
        .expect("log SVID ID");
    let leaf = auth
        .issue_leaf(&svid_id, now, DEFAULT_LEAF_TTL_SECS)
        .expect("issue log leaf");
    let resolver = Arc::new(RotatingSvidStore::new(&leaf).expect("log resolver"));
    let mtls_cfg = LogMtlsConfig::from_rotating_stores(
        trust_domain,
        region,
        resolver,
        auth.trust_bundle_store(),
    )
    .with_expected_shard(shard_name)
    .with_allowed_roles(LogPeerRole::control_plane());
    LogServer::bind_with_mtls("127.0.0.1:0", shared_log, mtls_cfg).expect("bind mTLS LogServer")
}

#[test]
fn log_client_live_root_source_mtls_preserves_live_job_roots_and_reuses_connection() {
    let trust_domain = "rvisor.test";
    let region = "us-east-1";
    let shard_name = "shard-0";
    let now = now_unix_secs();

    let tmp = TempDir::new("mtls-live-roots");
    let auth = TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority");
    let material = load_test_registry_svid_material(tmp.path(), &auth, trust_domain, region, now);

    // Seed a ColdBootSpec -> ImageIndex -> Data graph and an unreferenced orphan in LocalDirStore.
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let (data_a, _) = store.put_data(b"mtls-log-rootfs-a").unwrap();
    let (data_b, _) = store.put_data(b"mtls-log-rootfs-b").unwrap();
    let image_env = IndexEnvelope::new(
        IndexKind::ImageIndex,
        vec![data_a, data_b],
        b"RVIM".to_vec(),
    );
    let (image_id, _) = store.put_index(&image_env).unwrap();
    let spec = ColdBootSpec {
        image: image_id,
        argv: vec!["/bin/mtls-app".into()],
        env: vec!["PATH=/bin".into()],
        tty: false,
        options: Default::default(),
    };
    let (spec_id, _) = store.put_cold_boot_spec(&spec).unwrap();
    let (orphan_id, _) = store.put_data(b"mtls-log-unreferenced-orphan").unwrap();

    // Start a real mTLS-enabled LogServer and append a live job over mTLS.
    let term = LeaderTerm(1);
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, term));
    let mut log_server = start_mtls_log_server(
        &auth,
        trust_domain,
        region,
        shard_name,
        "log-1",
        shared_log.clone(),
        now,
    );
    let log_addr = log_server.local_addr();

    let connector =
        build_log_client_tls(&material, trust_domain, region, Some(shard_name.to_owned()))
            .expect("build log client mTLS connector");
    let mut log_client = LogClient::connect_with_mtls(
        log_addr,
        Duration::from_secs(5),
        &connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("connect mTLS LogClient");
    log_client
        .append_create(Some(term), cold_boot_create_req(spec_id, 1, 1_000), 1_000)
        .expect("append_create RPC")
        .expect("append_create committed");

    // Configure LogClientLiveRootSource with mTLS (exact shard).
    let src = Arc::new(
        LogClientLiveRootSource::new(vec![log_addr.to_string()], Duration::from_secs(5))
            .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, connector),
    );
    assert!(src.is_tls());
    assert!(
        format!("{src:?}").contains("tls: true"),
        "Debug should report tls: true, got {src:?}"
    );
    assert_eq!(src.live_job_roots().unwrap(), vec![spec_id]);
    // Second call exercises connection reuse over the live mTLS stream.
    assert_eq!(src.live_job_roots().unwrap(), vec![spec_id]);

    // Wildcard-shard connector (expected_shard = None) also succeeds against the mTLS LogServer.
    let wildcard_connector = build_log_client_tls(&material, trust_domain, region, None)
        .expect("build wildcard log client mTLS connector");
    let wildcard_src =
        LogClientLiveRootSource::new(vec![log_addr.to_string()], Duration::from_secs(5))
            .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, wildcard_connector);
    assert!(wildcard_src.is_tls());
    assert_eq!(wildcard_src.live_job_roots().unwrap(), vec![spec_id]);

    // Full GC mark+sweep preserves the live job's entire blob closure and sweeps the orphan.
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.path().join("state"), clock.clone()).unwrap(),
    );
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&registry),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        Arc::clone(&src) as Arc<dyn LiveRootSource>,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock.clone(),
    )
    .unwrap();
    let report = gc.collect().unwrap();
    assert_eq!(report.root_count, 1);
    assert_eq!(report.marked_count, 4);
    assert_eq!(report.deleted_count, 1);
    assert!(report.dangling_refs.is_empty());
    assert!(
        store.head(&orphan_id).unwrap().is_none(),
        "unreferenced orphan must be swept"
    );
    for live in [spec_id, image_id, data_a, data_b] {
        assert!(
            store.head(&live).unwrap().is_some(),
            "live blob {live:?} rooted over mTLS must survive GC"
        );
    }

    // Dropping the mTLS LogServer causes the cached connection + reconnect attempt to fail closed,
    // deleting zero blobs.
    let (orphan_after_outage, _) = store.put_data(b"mtls-log-outage-orphan").unwrap();
    drop(log_client);
    log_server.shutdown();

    let err = gc
        .collect()
        .expect_err("GC must fail closed when mTLS log server is down");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "expected RootSource live_jobs error, got {err:?}"
    );
    assert!(
        store.head(&orphan_after_outage).unwrap().is_some(),
        "fail-closed mTLS outage must delete zero blobs"
    );
}

#[test]
fn log_client_live_root_source_mtls_fail_closed_rejections() {
    let trust_domain = "rvisor.test";
    let region = "us-east-1";
    let now = now_unix_secs();

    let tmp = TempDir::new("mtls-fail-closed");
    let auth = TwoLoopAuthority::new(
        trust_domain,
        now,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("create TwoLoopAuthority");
    let material = load_test_registry_svid_material(tmp.path(), &auth, trust_domain, region, now);

    // 1. Fail-closed validation on build_log_client_tls.
    assert!(matches!(
        build_log_client_tls(&material, "", region, None),
        Err(RegistryError::InvalidInput(_))
    ));
    assert!(matches!(
        build_log_client_tls(&material, trust_domain, "", None),
        Err(RegistryError::InvalidInput(_))
    ));
    assert!(matches!(
        build_log_client_tls(&material, trust_domain, region, Some(String::new())),
        Err(RegistryError::InvalidInput(_))
    ));

    let connector =
        build_log_client_tls(&material, trust_domain, region, Some("shard-0".to_owned()))
            .expect("build log client mTLS connector");

    // 2. Plaintext LogServer must be rejected fail-closed by an mTLS LogClientLiveRootSource.
    let plain_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut plain_server = LogServer::bind("127.0.0.1:0", plain_log).expect("bind plaintext log");
    let plain_src = LogClientLiveRootSource::new(
        vec![plain_server.local_addr().to_string()],
        Duration::from_secs(2),
    )
    .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, connector.clone());
    let err = plain_src
        .live_job_roots()
        .expect_err("mTLS client against plaintext LogServer must fail closed");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "unexpected error against plaintext LogServer: {err:?}"
    );
    plain_server.shutdown();

    // 3. Wrong-shard mTLS LogServer must be rejected fail-closed and delete zero blobs.
    let wrong_shard_log = SharedShardLog::new(ShardLog::in_memory(1, LeaderTerm(1)));
    let mut wrong_shard_server = start_mtls_log_server(
        &auth,
        trust_domain,
        region,
        "shard-99",
        "log-wrong-shard",
        wrong_shard_log,
        now,
    );
    let store = Arc::new(LocalDirStore::open(tmp.path().join("blobs")).unwrap());
    let (orphan_id, _) = store.put_data(b"wrong-shard-protected-orphan").unwrap();
    let future_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
        + 10_000_000;
    let clock = Arc::new(ManualClock::new(future_ms));
    let registry = Arc::new(
        ManifestRegistry::open_with_clock(tmp.path().join("state"), clock.clone()).unwrap(),
    );
    let wrong_shard_src = Arc::new(
        LogClientLiveRootSource::new(
            vec![wrong_shard_server.local_addr().to_string()],
            Duration::from_secs(5),
        )
        .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, connector.clone()),
    );
    let gc = GarbageCollector::new(
        GcConfig::new(100, 100, 100, 1_000).unwrap(),
        Arc::clone(&registry),
        Arc::clone(&store) as Arc<dyn BlobStore>,
        wrong_shard_src,
        Arc::new(InMemoryVolumeRootSource::new()),
        clock,
    )
    .unwrap();
    let err = gc
        .collect()
        .expect_err("wrong-shard mTLS LogServer must fail closed");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "unexpected wrong-shard error: {err:?}"
    );
    assert!(
        store.head(&orphan_id).unwrap().is_some(),
        "wrong-shard rejection must delete zero blobs"
    );
    wrong_shard_server.shutdown();

    // 4. Wrong-region mTLS LogServer must be rejected fail-closed.
    let wrong_region_log = SharedShardLog::new(ShardLog::in_memory(2, LeaderTerm(1)));
    let mut wrong_region_server = start_mtls_log_server(
        &auth,
        trust_domain,
        "eu-west-1",
        "shard-0",
        "log-eu-1",
        wrong_region_log,
        now,
    );
    let wrong_region_src = LogClientLiveRootSource::new(
        vec![wrong_region_server.local_addr().to_string()],
        Duration::from_secs(5),
    )
    .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, connector.clone());
    let err = wrong_region_src
        .live_job_roots()
        .expect_err("wrong-region mTLS LogServer must fail closed");
    assert!(
        matches!(
            err,
            RegistryError::RootSource {
                source: "live_jobs",
                ..
            }
        ),
        "unexpected wrong-region error: {err:?}"
    );
    wrong_region_server.shutdown();

    // 5. unix:// and unix: endpoints under mTLS fail closed.
    for unix_addr in [
        "unix:///tmp/nonexistent-log.sock",
        "unix:/tmp/nonexistent-log.sock",
    ] {
        let unix_src = LogClientLiveRootSource::new(vec![unix_addr.into()], Duration::from_secs(5))
            .with_mtls(DEFAULT_LOG_TLS_SERVER_NAME, connector.clone());
        let err = unix_src
            .live_job_roots()
            .expect_err("unix endpoint under mTLS must fail closed");
        assert!(
            matches!(
                err,
                RegistryError::RootSource {
                    source: "live_jobs",
                    ..
                }
            ),
            "unexpected unix error: {err:?}"
        );
        assert!(err.to_string().contains("unix://"), "err={err}");
    }
}
