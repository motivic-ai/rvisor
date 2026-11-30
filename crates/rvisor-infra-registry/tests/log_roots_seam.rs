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
