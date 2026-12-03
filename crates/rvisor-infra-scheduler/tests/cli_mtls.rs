#![forbid(unsafe_code)]

//! Black-box CLI mTLS 1.3 integration tests for `rvisor-infra-scheduler`:
//! - Spawns real `rvisor-infra-log` (with `--tls-*`) and real `rvisor-infra-scheduler`
//!   (with `--log <addr> --tls-*`) child processes.
//! - Verifies plaintext rejection and unauthorized-role rejection on the scheduler's mTLS listener.
//! - Verifies `WorkerMtlsConnector` succeeds with a valid Worker SVID, joins the scheduler,
//!   receives a `SpawnBatch` for a job appended to the remote mTLS log, and commits an `ExitReport`
//!   back through the mTLS scheduler to the mTLS log.
//! - Rotates leaf SVID PEM files on disk and sends `SIGHUP` to `rvisor-infra-scheduler`, verifying
//!   new connections observe the rotated leaf certificate serial while existing connections survive.
//! - Verifies fail-closed CLI exit on partial `--tls-*` flags, `--tls-log-shard` without `--tls-*`,
//!   and wrong SVID role / region.

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_log::rpc::{ControlMessage, read_control_frame, write_control_frame};
use rvisor_infra_log::{
    DEFAULT_LOG_TLS_SERVER_NAME, JobState, LogClient, LogMtlsConfig, LogMtlsConnector, LogPeerRole,
    LogServer, ShardLog, SharedShardLog,
};
use rvisor_infra_scheduler::wire::read_worker_frame_after_magic;
use rvisor_infra_scheduler::{
    SchedulerConfig, SchedulerMtlsConfig, SchedulerServer, WorkerMtlsConnector,
};
use rvisor_infra_svid::{
    DEFAULT_INTERMEDIATE_TTL_SECS, DEFAULT_LEAF_TTL_SECS, DEFAULT_ROOT_TTL_SECS, LeafSvid,
    ParsedCert, RotatingSvidStore, SvidId, SvidPemPaths, SvidRole, SvidRoleKind, TrustBundle,
    TwoLoopAuthority, now_unix_secs, write_svid_pem_files,
};
use rvisor_protocol::{
    AdmitDecision, AffinityHint, BlobClass, BlobId, BlobTag, CreateFlags, CreateMode,
    DEFAULT_FRAME_VERSION, ExitReason, ExitRecord, ExitReport, FRAME_MAGIC, HashAlgorithm,
    HostArch, HostProbe, JobCreateRequest, JobId, JobKind, JobRuntime, JobTier, JoinRequest,
    LeaderTerm, LeaseRenewRequest, PreemptionOutcome, RECORD_VERSION, RequestId, SpawnAdmitReply,
    WorkerMessage,
};

const TRUST_DOMAIN: &str = "rvisor.internal";
const REGION: &str = "us-west";

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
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

impl ChildGuard {
    fn id(&self) -> u32 {
        self.0.id()
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

enum RemoteLogInstance {
    Binary {
        _child: ChildGuard,
        addr: SocketAddr,
    },
    InProcess {
        server: LogServer,
        addr: SocketAddr,
    },
}

impl RemoteLogInstance {
    fn addr(&self) -> SocketAddr {
        match self {
            Self::Binary { addr, .. } | Self::InProcess { addr, .. } => *addr,
        }
    }
}

impl Drop for RemoteLogInstance {
    fn drop(&mut self) {
        if let Self::InProcess { server, .. } = self {
            server.shutdown();
        }
    }
}

fn bootstrap_authority(now: i64) -> TwoLoopAuthority {
    TwoLoopAuthority::new(
        TRUST_DOMAIN,
        now - 60,
        DEFAULT_ROOT_TTL_SECS,
        DEFAULT_INTERMEDIATE_TTL_SECS,
    )
    .expect("bootstrap TwoLoopAuthority")
}

fn issue_leaf(auth: &TwoLoopAuthority, role: &SvidRole, now: i64) -> LeafSvid {
    let id = SvidId::from_role(TRUST_DOMAIN, role).expect("valid SvidId");
    auth.issue_leaf(&id, now - 60, DEFAULT_LEAF_TTL_SECS)
        .expect("issue leaf SVID")
}

fn leaf_serial(leaf: &LeafSvid) -> Vec<u8> {
    ParsedCert::from_der(leaf.cert_chain_der[0].as_ref())
        .expect("parse leaf cert DER")
        .serial
}

fn peer_scheduler_leaf_serial(connector: &WorkerMtlsConnector, addr: SocketAddr) -> Vec<u8> {
    let (stream, _peer) = connector
        .connect(addr)
        .expect("connect mTLS to inspect scheduler leaf serial");
    let (conn, _tcp) = stream.into_inner();
    let certs = conn
        .peer_certificates()
        .expect("peer certificates present after mTLS handshake");
    ParsedCert::from_der(certs[0].as_ref())
        .expect("parse peer leaf DER")
        .serial
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(path) {
            let trimmed = contents.trim();
            if let Ok(addr) = trimmed.parse::<SocketAddr>() {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for addr file {} to contain a SocketAddr",
        path.display()
    );
}

fn find_log_binary() -> Option<PathBuf> {
    let sched_bin = Path::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"));
    let bin_dir = sched_bin.parent()?;
    let candidate = bin_dir.join(if cfg!(windows) {
        "rvisor-infra-log.exe"
    } else {
        "rvisor-infra-log"
    });
    candidate.is_file().then_some(candidate)
}

fn start_mtls_log(
    tmp: &TempDir,
    shard_id: u16,
    log_leaf: &LeafSvid,
    bundle: &TrustBundle,
    auth: &TwoLoopAuthority,
) -> RemoteLogInstance {
    if let Some(log_bin) = find_log_binary() {
        let state_dir = tmp.path().join("log-state");
        let addr_file = tmp.path().join("log.addr");
        let log_paths = SvidPemPaths::new(
            tmp.path().join("log.crt"),
            tmp.path().join("log.key"),
            tmp.path().join("log-bundle.pem"),
            TRUST_DOMAIN,
        );
        write_svid_pem_files(&log_paths, log_leaf, bundle).expect("write log PEMs");

        let child = ChildGuard(
            Command::new(log_bin)
                .args([
                    "--listen",
                    "127.0.0.1:0",
                    "--state-dir",
                    state_dir.to_str().unwrap(),
                    "--addr-file",
                    addr_file.to_str().unwrap(),
                    "--shard-id",
                    &shard_id.to_string(),
                    "--tls-cert",
                    log_paths.cert_chain.to_str().unwrap(),
                    "--tls-key",
                    log_paths.private_key.to_str().unwrap(),
                    "--tls-trust-bundle",
                    log_paths.trust_bundle.to_str().unwrap(),
                    "--tls-trust-domain",
                    TRUST_DOMAIN,
                    "--tls-region",
                    REGION,
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .expect("spawn rvisor-infra-log"),
        );
        let addr = wait_for_addr_file(&addr_file, Duration::from_secs(5));
        RemoteLogInstance::Binary {
            _child: child,
            addr,
        }
    } else {
        let resolver = Arc::new(RotatingSvidStore::new(log_leaf).expect("log resolver"));
        let mtls_cfg = LogMtlsConfig::from_rotating_stores(
            TRUST_DOMAIN,
            REGION,
            resolver,
            auth.trust_bundle_store(),
        )
        .with_expected_shard(format!("shard-{shard_id}"))
        .with_allowed_roles(LogPeerRole::control_plane());
        let shared = SharedShardLog::new(ShardLog::in_memory(shard_id, LeaderTerm(1)));
        let server =
            LogServer::bind_with_mtls("127.0.0.1:0", shared, mtls_cfg).expect("bind mTLS log");
        let addr = server.local_addr();
        RemoteLogInstance::InProcess { server, addr }
    }
}

fn make_probe() -> HostProbe {
    HostProbe {
        arch: HostArch::Arm64,
        cpu_feature_fingerprint: [0x11; 32],
        total_memory_mib: 16_384,
        total_cpu_millis: 8_000,
        has_kvm: false,
        vivid: false,
        vivid_partial_restore: false,
        reclaimable: false,
        reclaim_notice_ms: 0,
        gpu_count: 0,
        kernel_major: 6,
        kernel_minor: 12,
        page_size_bytes: 4096,
        user_va_bits: 48,
        gpu_classes: Vec::new(),
        warden_build_digest: [0; 32],
    }
}

fn make_join_request(identity: &str) -> WorkerMessage {
    WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: DEFAULT_FRAME_VERSION,
        max_protocol_version: DEFAULT_FRAME_VERSION,
        identity: identity.into(),
        listen_addr: "127.0.0.1:42001".into(),
        tunnel_addr: String::new(),
        probe: make_probe(),
    })
}

fn make_create(req_id: RequestId) -> JobCreateRequest {
    JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        kind: JobKind::Sandbox,
        runtime: JobRuntime::Rvisor,
        shape_class: 1,
        tenant_id: 77,
        request_id: req_id,
        manifest_digest: [0x11; 32],
        spec_digest: [0x22; 32],
        cpu_millis: 1000,
        memory_mib: 512,
        deadline_unix_ms: 1_900_000_000_000,
        flags: CreateFlags::new(
            CreateMode::Create,
            JobTier::OnDemand,
            PreemptionOutcome::Move,
            false,
        ),
        policy_id: 5,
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

fn write_msg<W: Write>(stream: &mut W, msg: &WorkerMessage, corr: u64) {
    let bytes = msg.encode_frame(corr).expect("encode worker message");
    stream.write_all(&bytes).expect("write frame");
    stream.flush().expect("flush frame");
}

fn read_msg<R: Read>(stream: &mut R) -> WorkerMessage {
    let mut magic = [0u8; 4];
    stream.read_exact(&mut magic).expect("read frame magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_hdr, msg) = read_worker_frame_after_magic(stream, magic).expect("read worker frame");
    msg
}

#[test]
fn cli_mtls_remote_log_worker_placement_authz_and_sighup_rotation() {
    let tmp = TempDir::new("rvisor-sched-cli-mtls");
    let shard_id = 3u16;
    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle_store = auth.trust_bundle_store();
    let bundle = bundle_store.current();

    // 1. Start real mTLS rvisor-infra-log on shard 3 (`shard-3`).
    let log_leaf = issue_leaf(&auth, &SvidRole::log(REGION, "shard-3", "node-1"), now);
    let remote_log = start_mtls_log(&tmp, shard_id, &log_leaf, &bundle, &auth);
    let log_addr = remote_log.addr();

    // 2. Write Scheduler SVID PEMs and spawn real rvisor-infra-scheduler with `--log` + `--tls-*`.
    let sched_paths = SvidPemPaths::new(
        tmp.path().join("sched.crt"),
        tmp.path().join("sched.key"),
        tmp.path().join("sched-bundle.pem"),
        TRUST_DOMAIN,
    );
    let sched_leaf1 = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"), now);
    let serial1 = leaf_serial(&sched_leaf1);
    write_svid_pem_files(&sched_paths, &sched_leaf1, &bundle).expect("write sched PEMs");

    let sched_addr_file = tmp.path().join("sched.addr");
    let mut sched_child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--log",
                &log_addr.to_string(),
                "--addr-file",
                sched_addr_file.to_str().unwrap(),
                "--shard-id",
                &shard_id.to_string(),
                "--tls-cert",
                sched_paths.cert_chain.to_str().unwrap(),
                "--tls-key",
                sched_paths.private_key.to_str().unwrap(),
                "--tls-trust-bundle",
                sched_paths.trust_bundle.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-scheduler"),
    );
    let sched_addr = wait_for_addr_file(&sched_addr_file, Duration::from_secs(5));

    // 3. Plaintext client must be rejected cleanly on the mTLS scheduler listener.
    {
        let mut plain = TcpStream::connect(sched_addr).expect("tcp connect plaintext");
        plain
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("set read timeout");
        plain
            .set_write_timeout(Some(Duration::from_secs(2)))
            .expect("set write timeout");
        let join_bytes = make_join_request("plain-worker")
            .encode_frame(1)
            .expect("encode join");
        let _ = plain.write_all(&join_bytes);
        let mut buf = [0u8; 4];
        match plain.read_exact(&mut buf) {
            Err(_) => {}
            Ok(()) => assert_ne!(
                buf, FRAME_MAGIC,
                "plaintext client must never receive an RVSP frame from mTLS scheduler"
            ),
        }
    }

    // 4. Unauthorized role (`Api` SVID) must be rejected on the mTLS scheduler listener.
    {
        let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-unauthorized"), now);
        let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver"));
        let bad_connector =
            WorkerMtlsConnector::new(TRUST_DOMAIN, REGION, api_resolver, bundle_store.clone())
                .expect("build unauthorized connector");
        match bad_connector.connect(sched_addr) {
            Err(_) => {}
            Ok((mut stream, _)) => {
                let _ = stream
                    .get_ref()
                    .set_read_timeout(Some(Duration::from_secs(2)));
                let join_bytes = make_join_request("api-impostor")
                    .encode_frame(1)
                    .expect("encode join");
                let _ = stream.write_all(&join_bytes);
                let _ = stream.flush();
                let mut buf = [0u8; 4];
                assert!(
                    stream.read_exact(&mut buf).is_err(),
                    "unauthorized Api SVID must be rejected by scheduler"
                );
            }
        }
    }

    // 5. Authorized Worker SVID connects via WorkerMtlsConnector, joins, places a job from the
    //    remote mTLS log, and reports exit back through the mTLS scheduler to the mTLS log.
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-1"), now);
    let worker_resolver = Arc::new(RotatingSvidStore::new(&worker_leaf).expect("worker resolver"));
    let worker_connector =
        WorkerMtlsConnector::new(TRUST_DOMAIN, REGION, worker_resolver, bundle_store.clone())
            .expect("build WorkerMtlsConnector");

    assert_eq!(
        peer_scheduler_leaf_serial(&worker_connector, sched_addr),
        serial1
    );

    let (mut worker_stream, verified_sched) = worker_connector
        .connect(sched_addr)
        .expect("worker mTLS connect");
    assert_eq!(verified_sched.region, REGION);
    assert_eq!(verified_sched.scheduler_id, "sched-1");
    worker_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .expect("set read timeout");
    worker_stream
        .get_ref()
        .set_write_timeout(Some(Duration::from_secs(5)))
        .expect("set write timeout");

    write_msg(&mut worker_stream, &make_join_request("worker-mtls-1"), 1);
    let join_resp = match read_msg(&mut worker_stream) {
        WorkerMessage::JoinResponse(resp) => resp,
        other => panic!("expected JoinResponse, got {other:?}"),
    };
    assert!(join_resp.worker_id > 0);

    // Append a job create to the remote mTLS log via an authorized API LogMtlsConnector.
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    let api_resolver = Arc::new(RotatingSvidStore::new(&api_leaf).expect("api resolver"));
    let log_connector = LogMtlsConnector::from_rotating_stores(
        TRUST_DOMAIN,
        REGION,
        Some("shard-3".into()),
        api_resolver,
        bundle_store,
    )
    .expect("build LogMtlsConnector");
    let mut log_client = LogClient::connect_with_mtls(
        log_addr,
        Duration::from_secs(3),
        &log_connector,
        DEFAULT_LOG_TLS_SERVER_NAME,
    )
    .expect("connect API mTLS LogClient");

    let created = log_client
        .append_create(None, make_create([0x42; 16]), 1_700_000_000_000)
        .expect("append_create rpc")
        .expect("append_create committed");
    let job_id = created.job_id;
    assert_eq!(job_id.shard, shard_id);

    // Worker receives SpawnBatch over mTLS.
    let spawn_item = match read_msg(&mut worker_stream) {
        WorkerMessage::SpawnBatch(batch) => {
            assert_eq!(batch.items.len(), 1);
            batch.items[0]
        }
        other => panic!("expected SpawnBatch, got {other:?}"),
    };
    assert_eq!(spawn_item.job_id, job_id);

    // Worker admits and reports clean exit over mTLS.
    write_msg(
        &mut worker_stream,
        &WorkerMessage::SpawnAdmitReply(SpawnAdmitReply {
            request_id: spawn_item.request_id,
            job_id,
            attempt: spawn_item.attempt,
            decision: AdmitDecision::Admitted,
        }),
        2,
    );
    write_msg(
        &mut worker_stream,
        &WorkerMessage::ExitReport(ExitReport {
            lease_term: join_resp.lease_term,
            record: ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: join_resp.worker_id,
                epoch: spawn_item.epoch,
                attempt: spawn_item.attempt,
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_001_000,
                cpu_usec_total: 500,
                mem_byte_ms_total: 1024,
            },
            result: BlobId::ZERO,
        }),
        3,
    );

    // Worker receives ExitAck over mTLS.
    match read_msg(&mut worker_stream) {
        WorkerMessage::ExitAck {
            job_id: ack_job,
            attempt,
            epoch,
        } => {
            assert_eq!(ack_job, job_id);
            assert_eq!(attempt, spawn_item.attempt);
            assert_eq!(epoch, spawn_item.epoch);
        }
        other => panic!("expected ExitAck, got {other:?}"),
    }

    // Verify the remote mTLS log recorded the terminal Exited state.
    let status = log_client.query_job(job_id).expect("query_job");
    assert!(status.found);
    assert_eq!(status.state, JobState::Exited);

    // 6. Rotate scheduler leaf SVID PEMs on disk and send SIGHUP; verify new connections
    //    observe the rotated leaf certificate serial!
    #[cfg(unix)]
    {
        let sched_leaf2 = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-1"), now);
        let serial2 = leaf_serial(&sched_leaf2);
        assert_ne!(serial1, serial2, "rotated leaf must have a fresh serial");
        write_svid_pem_files(&sched_paths, &sched_leaf2, &bundle)
            .expect("overwrite rotated sched PEMs");

        let status = Command::new("kill")
            .args(["-HUP", &sched_child.id().to_string()])
            .status()
            .expect("send SIGHUP to scheduler");
        assert!(status.success(), "kill -HUP failed: {status}");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observed_serial = Vec::new();
        while Instant::now() < deadline {
            observed_serial = peer_scheduler_leaf_serial(&worker_connector, sched_addr);
            if observed_serial == serial2 {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            observed_serial, serial2,
            "scheduler must present rotated leaf serial after SIGHUP"
        );

        // Existing mTLS worker stream continues working cleanly after rotation:
        // renew lease over the already-open stream.
        write_msg(
            &mut worker_stream,
            &WorkerMessage::LeaseRenewRequest(LeaseRenewRequest {
                worker_id: join_resp.worker_id,
                current_lease_term: join_resp.lease_term,
                draining: false,
                drain_until_ms: 0,
            }),
            4,
        );
        match read_msg(&mut worker_stream) {
            WorkerMessage::LeaseRenewResponse(resp) => {
                assert!(resp.accepted, "lease renewal must succeed after SIGHUP");
            }
            other => panic!("expected LeaseRenewResponse, got {other:?}"),
        }

        // Graceful SIGTERM shutdown exits 0.
        let term_status = Command::new("kill")
            .args(["-TERM", &sched_child.id().to_string()])
            .status()
            .expect("send SIGTERM to scheduler");
        assert!(term_status.success(), "kill -TERM failed: {term_status}");
        let exit = sched_child
            .0
            .wait()
            .expect("wait on scheduler after SIGTERM");
        assert!(
            exit.success(),
            "scheduler should exit 0 on SIGTERM, got {exit}"
        );
    }

    drop(worker_stream);
    drop(sched_child);
    drop(remote_log);
}

/// Run a negative CLI command with a bounded deadline so a fail-open regression fails fast
/// instead of hanging until the outer test timeout.
fn run_expect_failure(args: &[&str], timeout: Duration) -> (std::process::ExitStatus, String) {
    let mut guard = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-scheduler for negative CLI test"),
    );
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(status) = guard.0.try_wait().expect("try_wait child") {
            let mut stderr = String::new();
            if let Some(mut err_pipe) = guard.0.stderr.take() {
                let _ = err_pipe.read_to_string(&mut stderr);
            }
            return (status, stderr);
        }
        if Instant::now() >= deadline {
            panic!("scheduler CLI did not fail closed within {timeout:?} for args {args:?}");
        }
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn cli_binary_rejects_partial_tls_flags() {
    let tmp = TempDir::new("rvisor-sched-cli-partial-tls");
    let state_dir = tmp.path().join("state");

    let (status, stderr) = run_expect_failure(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            "/nonexistent/cert.pem",
            "--tls-key",
            "/nonexistent/key.pem",
        ],
        Duration::from_secs(10),
    );

    assert!(
        !status.success(),
        "partial --tls-* flags must exit non-zero"
    );
    assert!(
        stderr.contains("partial TLS configuration"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_binary_rejects_tls_log_shard_without_tls_flags() {
    let tmp = TempDir::new("rvisor-sched-cli-shard-only");
    let state_dir = tmp.path().join("state");

    let (status, stderr) = run_expect_failure(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-log-shard",
            "shard-0",
        ],
        Duration::from_secs(10),
    );

    assert!(
        !status.success(),
        "--tls-log-shard without --tls-* must exit non-zero"
    );
    assert!(
        stderr.contains("--tls-log-shard requires"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_binary_rejects_non_scheduler_leaf_svid() {
    let tmp = TempDir::new("rvisor-sched-cli-wrong-role");
    let state_dir = tmp.path().join("state");

    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle = auth.trust_bundle_store().current();
    let paths = SvidPemPaths::new(
        tmp.path().join("api.crt"),
        tmp.path().join("api.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-1"), now);
    write_svid_pem_files(&paths, &api_leaf, &bundle).expect("write api PEMs");

    let (status, stderr) = run_expect_failure(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        Duration::from_secs(10),
    );

    assert!(
        !status.success(),
        "non-Scheduler leaf SVID must be rejected at startup"
    );
    assert!(
        stderr.contains("expected Scheduler"),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn cli_binary_rejects_wrong_region_leaf_svid() {
    let tmp = TempDir::new("rvisor-sched-cli-wrong-region");
    let state_dir = tmp.path().join("state");

    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle = auth.trust_bundle_store().current();
    let paths = SvidPemPaths::new(
        tmp.path().join("sched.crt"),
        tmp.path().join("sched.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    let sched_leaf = issue_leaf(&auth, &SvidRole::scheduler("us-east", "sched-1"), now);
    write_svid_pem_files(&paths, &sched_leaf, &bundle).expect("write sched PEMs");

    let (status, stderr) = run_expect_failure(
        &[
            "--listen",
            "127.0.0.1:0",
            "--state-dir",
            state_dir.to_str().unwrap(),
            "--tls-cert",
            paths.cert_chain.to_str().unwrap(),
            "--tls-key",
            paths.private_key.to_str().unwrap(),
            "--tls-trust-bundle",
            paths.trust_bundle.to_str().unwrap(),
            "--tls-trust-domain",
            TRUST_DOMAIN,
            "--tls-region",
            REGION,
        ],
        Duration::from_secs(10),
    );

    assert!(
        !status.success(),
        "wrong-region leaf SVID must be rejected at startup"
    );
    assert!(stderr.contains("region"), "unexpected stderr: {stderr}");
}

#[test]
fn cli_mtls_embedded_log_rejects_worker_svid_on_rvsc_and_enforces_role_separation() {
    let tmp = TempDir::new("rvisor-sched-cli-role-sep");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("sched.addr");

    let now = now_unix_secs();
    let auth = bootstrap_authority(now);
    let bundle = auth.trust_bundle_store().current();

    let sched_leaf = issue_leaf(&auth, &SvidRole::scheduler(REGION, "sched-emb"), now);
    let worker_leaf = issue_leaf(&auth, &SvidRole::worker(REGION, "worker-emb"), now);
    let api_leaf = issue_leaf(&auth, &SvidRole::api(REGION, "api-emb"), now);

    let sched_paths = SvidPemPaths::new(
        tmp.path().join("sched.crt"),
        tmp.path().join("sched.key"),
        tmp.path().join("bundle.pem"),
        TRUST_DOMAIN,
    );
    write_svid_pem_files(&sched_paths, &sched_leaf, &bundle).expect("write sched PEMs");

    // 1. CLI embedded-log mode (`--state-dir` + `--tls-*`): Worker SVID cannot speak RVSC.
    let mut sched_proc = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-scheduler"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--addr-file",
                addr_file.to_str().unwrap(),
                "--state-dir",
                state_dir.to_str().unwrap(),
                "--tls-cert",
                sched_paths.cert_chain.to_str().unwrap(),
                "--tls-key",
                sched_paths.private_key.to_str().unwrap(),
                "--tls-trust-bundle",
                sched_paths.trust_bundle.to_str().unwrap(),
                "--tls-trust-domain",
                TRUST_DOMAIN,
                "--tls-region",
                REGION,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn embedded-log mTLS scheduler"),
    );
    let cli_addr = wait_for_addr_file(&addr_file, Duration::from_secs(10));

    let worker_store = Arc::new(RotatingSvidStore::new(worker_leaf.clone()));
    let worker_connector = WorkerMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(&worker_store),
        auth.trust_bundle_store(),
    )
    .expect("worker connector");

    // Worker sends RVSC ControlMessage::Ping — must be dropped with no reply.
    let (mut rvsc_stream, _) = worker_connector
        .connect_scheduler(cli_addr)
        .expect("worker TLS handshake to embedded-log scheduler");
    rvsc_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write_control_frame(&mut rvsc_stream, &ControlMessage::Ping, 1).expect("write RVSC Ping");
    let _ = rvsc_stream.flush();
    assert!(
        !matches!(read_control_frame(&mut rvsc_stream), Ok(Some(_))),
        "Worker SVID must never receive an RVSC reply from embedded-log mTLS scheduler"
    );

    // Same Worker SVID speaking RVSP still joins cleanly.
    let (mut rvsp_stream, _) = worker_connector
        .connect_scheduler(cli_addr)
        .expect("worker TLS handshake for RVSP");
    rvsp_stream
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let join_frame = WorkerMessage::JoinRequest(JoinRequest {
        min_protocol_version: DEFAULT_FRAME_VERSION,
        max_protocol_version: DEFAULT_FRAME_VERSION,
        identity: "worker-emb".to_owned(),
        listen_addr: "127.0.0.1:19999".to_owned(),
        tunnel_addr: String::new(),
        probe: HostProbe {
            arch: HostArch::X86_64,
            has_kvm: true,
            vivid: false,
            vivid_partial_restore: false,
            cpu_millis_total: 4_000,
            memory_mib_total: 8_192,
            gpu_count: 0,
            gpu_model: String::new(),
            gpu_classes: Vec::new(),
            cpu_fingerprint: [0x11; 32],
            reclaimable: false,
            shape_class: 0,
        },
    })
    .encode_frame_with_version(DEFAULT_FRAME_VERSION, 1)
    .expect("encode JoinRequest");
    rvsp_stream
        .write_all(&join_frame)
        .expect("write JoinRequest");
    rvsp_stream.flush().expect("flush JoinRequest");
    let mut magic = [0u8; 4];
    rvsp_stream
        .read_exact(&mut magic)
        .expect("read reply magic");
    assert_eq!(magic, FRAME_MAGIC);
    let (_, reply) = read_worker_frame_after_magic(&mut rvsp_stream, magic).expect("decode reply");
    assert!(
        matches!(reply, WorkerMessage::JoinReply(_)),
        "expected JoinReply, got {reply:?}"
    );
    drop(rvsp_stream);
    drop(sched_proc);

    // 2. Embedded-log mTLS listener allowing both Worker and Api roles:
    //    Api SVID may speak RVSC, but must be rejected on RVSP; Worker SVID may speak RVSP,
    //    but must be rejected on RVSC.
    let sched_store = Arc::new(RotatingSvidStore::new(sched_leaf));
    let mtls_cfg =
        SchedulerMtlsConfig::new(TRUST_DOMAIN, REGION, sched_store, auth.trust_bundle_store())
            .expect("scheduler mtls cfg")
            .with_additional_role(SvidRoleKind::Api);
    let server = SchedulerServer::start(
        SchedulerConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1))),
        )
        .with_mtls(mtls_cfg),
    )
    .expect("start embedded-log mTLS scheduler with Api role");
    let srv_addr = server.local_addr();

    let api_store = Arc::new(RotatingSvidStore::new(api_leaf));
    let api_as_worker_connector = WorkerMtlsConnector::new(
        TRUST_DOMAIN,
        REGION,
        Arc::clone(&api_store),
        auth.trust_bundle_store(),
    )
    .expect("api connector to scheduler");

    // Api SVID sending RVSP JoinRequest must be dropped with no reply.
    let (mut api_rvsp, _) = api_as_worker_connector
        .connect_scheduler(srv_addr)
        .expect("api TLS handshake for RVSP probe");
    api_rvsp
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    api_rvsp
        .write_all(&join_frame)
        .expect("write RVSP JoinRequest");
    api_rvsp.flush().expect("flush RVSP JoinRequest");
    let mut reply_buf = [0u8; 4];
    assert!(
        api_rvsp.read_exact(&mut reply_buf).is_err(),
        "Api SVID must never receive an RVSP reply"
    );

    // Same Api SVID sending RVSC ControlMessage::Ping succeeds.
    let (mut api_rvsc, _) = api_as_worker_connector
        .connect_scheduler(srv_addr)
        .expect("api TLS handshake for RVSC");
    api_rvsc
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    write_control_frame(&mut api_rvsc, &ControlMessage::Ping, 2).expect("write RVSC Ping");
    api_rvsc.flush().expect("flush RVSC Ping");
    let pong = read_control_frame(&mut api_rvsc).expect("read RVSC Pong");
    assert!(
        matches!(pong, Some((_, ControlMessage::Pong))),
        "expected RVSC Pong for Api SVID, got {pong:?}"
    );

    // Worker SVID sending RVSC on the same dual-role listener is still rejected.
    let (mut worker_rvsc, _) = worker_connector
        .connect_scheduler(srv_addr)
        .expect("worker TLS handshake on dual-role listener");
    worker_rvsc
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    write_control_frame(&mut worker_rvsc, &ControlMessage::Ping, 3).expect("write RVSC Ping");
    let _ = worker_rvsc.flush();
    assert!(
        !matches!(read_control_frame(&mut worker_rvsc), Ok(Some(_))),
        "Worker SVID must be rejected on RVSC even when Api role is enabled"
    );

    server.shutdown();
}
