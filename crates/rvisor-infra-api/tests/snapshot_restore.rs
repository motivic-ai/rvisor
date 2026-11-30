#![forbid(unsafe_code)]

//! Sandboxes from snapshots through the API: snapshot routing to the hosting worker, resume
//! (same job id, remembered worker first) and clone (new job id) from a manifest, the
//! double-resume refusal, idempotent retries, and what resume and cancel mean for a stopped
//! job (last exit `Moved`). A manifest belongs to the tenant whose job was snapshotted: the
//! owner is recorded in the log, and another tenant's manifest answers like an unknown one.
//! HTTP and `RVRP`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{
    CURRENT_SHARD_SM_VERSION, ExitOutcome, JobState, LogServer, ReadyReport, SHARD_SM_VERSION_V1,
    ShardLog, ShardStateMachineVersion, SharedShardLog,
};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, CreateMode, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, HostArch, JobId, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch, PlacementKind,
    PlacementRecord, RECORD_VERSION, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotResponse, SnapshotStatus, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerMessage,
};
use rvisor_rpc::edge::{
    EdgeServiceClient, JobTier as RpcTier, PreemptionOutcome as RpcPreemption, RestoreMode,
    RestoreSandboxRequest, SnapshotMode as RpcSnapshotMode, SnapshotSandboxRequest,
};
use rvisor_rpc::{CallOptions, ClientConn, ClientConnectConfig, StatusCode};

const TERM: LeaderTerm = LeaderTerm(5);
const WORKER: u64 = 42;
const MANIFEST: [u8; 32] = [0xab; 32];

const ADMIN_KEY: &str = "admin-root-key";
const KEY_A: &str = "tenant-a-key-0123456789abcdef";
const KEY_B: &str = "tenant-b-key-0123456789abcdef";
const TENANT_A: u64 = 10;
const TENANT_B: u64 = 20;

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn manifest_hex() -> String {
    hex(&MANIFEST)
}

type OnTerminate = Box<dyn Fn(TerminateRequest) -> TerminateStatus + Send>;

/// Answers `SnapshotRequest` with `status` (the current manifest when `Committed`) and
/// `TerminateRequest` with `Delivered` (or what `on_terminate` says), recording what it
/// received.
struct MockWorker {
    addr: SocketAddr,
    snapshots: Arc<Mutex<Vec<SnapshotRequest>>>,
    terminates: Arc<Mutex<Vec<TerminateRequest>>>,
    status: Arc<Mutex<SnapshotStatus>>,
    manifest: Arc<Mutex<[u8; 32]>>,
    on_terminate: Arc<Mutex<Option<OnTerminate>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let snapshots = Arc::new(Mutex::new(Vec::new()));
        let terminates = Arc::new(Mutex::new(Vec::new()));
        let status = Arc::new(Mutex::new(SnapshotStatus::Committed));
        let stop = Arc::new(AtomicBool::new(false));
        let manifest = Arc::new(Mutex::new(MANIFEST));
        let on_terminate: Arc<Mutex<Option<OnTerminate>>> = Arc::new(Mutex::new(None));
        let (snaps, terms, st, stop_c, manifest_c, on_term) = (
            Arc::clone(&snapshots),
            Arc::clone(&terminates),
            Arc::clone(&status),
            Arc::clone(&stop),
            Arc::clone(&manifest),
            Arc::clone(&on_terminate),
        );
        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                let mut stream = match listener.accept() {
                    Ok((s, _)) => s,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2));
                        continue;
                    }
                    Err(_) => break,
                };
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                if stream.read_exact(&mut hdr_buf).is_err() {
                    continue;
                }
                let hdr = FrameHeader::decode(&hdr_buf).expect("frame header");
                let mut full = hdr_buf.to_vec();
                let mut payload = vec![0u8; hdr.payload_len as usize];
                if stream.read_exact(&mut payload).is_err() {
                    continue;
                }
                full.extend_from_slice(&payload);
                let (_, msg) = WorkerMessage::decode_frame(&full).expect("worker message");
                let reply = match msg {
                    WorkerMessage::SnapshotRequest(req) => {
                        snaps.lock().unwrap().push(req);
                        let status = *st.lock().unwrap();
                        let committed = status == SnapshotStatus::Committed;
                        WorkerMessage::SnapshotResponse(SnapshotResponse {
                            job_id: req.job_id,
                            epoch: req.epoch,
                            status,
                            captured_parts: if committed {
                                req.parts
                            } else {
                                SnapshotParts::NONE
                            },
                            manifest: if committed {
                                BlobId::new(
                                    BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                                    *manifest_c.lock().unwrap(),
                                )
                            } else {
                                BlobId::ZERO
                            },
                            dirty_bytes: 0,
                            message: format!("{status:?}"),
                        })
                    }
                    WorkerMessage::TerminateRequest(req) => {
                        terms.lock().unwrap().push(req);
                        let status = on_term
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map_or(TerminateStatus::Delivered, |f| f(req));
                        WorkerMessage::TerminateResponse(TerminateResponse {
                            job_id: req.job_id,
                            status,
                        })
                    }
                    other => panic!("unexpected message {other:?}"),
                };
                let wire = reply
                    .encode_frame(hdr.correlation_id)
                    .expect("encode reply");
                let _ = stream.write_all(&wire);
            }
        });
        Self {
            addr,
            snapshots,
            terminates,
            status,
            manifest,
            on_terminate,
            stop,
            handle: Some(handle),
        }
    }

    fn set_manifest(&self, m: [u8; 32]) {
        *self.manifest.lock().unwrap() = m;
    }

    fn set_status(&self, s: SnapshotStatus) {
        *self.status.lock().unwrap() = s;
    }
}

impl Drop for MockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// One shard served over `RVSC` (so the API reaches it as a remote log), one mock worker.
struct Stack {
    log: SharedShardLog,
    log_server: LogServer,
    worker: MockWorker,
    api: ApiServer,
}

/// An API front for the log at `log_addr`; with `tenants`, one that knows tenants A and B by
/// their keys and an admin key (every front is given the same keys, as replicas would be).
fn start_api(log_addr: SocketAddr, tenants: bool) -> ApiServer {
    let mut cfg = ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_addr),
    )
    .with_rpc_listen("127.0.0.1:0".parse().unwrap());
    if tenants {
        let registry = TenantRegistry::new();
        for (id, key) in [(TENANT_A, KEY_A), (TENANT_B, KEY_B)] {
            let mut t = TenantRecord::new(id, format!("tenant-{id}"), TenantQuotaMode::HomeShard);
            t.on_demand = TierQuota::unlimited();
            t.spot = TierQuota::unlimited();
            registry.create_tenant(t).unwrap();
            registry.register_api_key(id, "k", key).unwrap();
        }
        cfg = cfg
            .with_api_key(Some(ADMIN_KEY.to_owned()))
            .with_tenants(registry);
    }
    ApiServer::start(cfg).expect("start api")
}

impl Stack {
    fn start() -> Self {
        Self::start_with(false)
    }

    fn start_with(tenants: bool) -> Self {
        Self::start_with_version(tenants, CURRENT_SHARD_SM_VERSION)
    }

    fn start_with_version(tenants: bool, sm_version: ShardStateMachineVersion) -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory_with_version(0, TERM, sm_version));
        let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
        let worker = MockWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: WORKER,
            identity: "worker-42".into(),
            listen_addr: worker.addr.to_string(),
            arch: HostArch::X86_64,
            lease_term: LeaseTerm(11),
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 16384,
            free_memory_mib: 16384,
            reclaimable: true,
            draining: false,
            active_jobs: 0,
        });
        let api = start_api(log_server.local_addr(), tenants);
        Self {
            log,
            log_server,
            worker,
            api,
        }
    }

    fn post(&self, path: &str, body: &str) -> (u16, String) {
        http(self.api.local_addr(), "POST", path, body)
    }

    fn post_as(&self, key: &str, path: &str, body: &str) -> (u16, String) {
        http_as(self.api.local_addr(), Some(key), "POST", path, body)
    }

    /// Create a sandbox as `key`, run it, and snapshot it (`mode`) to `manifest`.
    fn snapshot_as(&self, key: &str, request_id: u8, mode: &str, manifest: [u8; 32]) -> JobId {
        let (status, resp) = self.post_as(
            key,
            "/v1/sandboxes",
            &format!(
                r#"{{"request_id":"{}"}}"#,
                hex(&[request_id; 32])[..32].to_owned()
            ),
        );
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.run(job, 1);
        self.worker.set_manifest(manifest);
        let (status, resp) = self.post_as(
            key,
            &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
            &format!(r#"{{"mode":"{mode}"}}"#),
        );
        assert_eq!(status, 200, "{resp}");
        assert!(resp.contains(&hex(&manifest)), "{resp}");
        job
    }

    fn get(&self, path: &str) -> (u16, String) {
        http(self.api.local_addr(), "GET", path, "")
    }

    /// Commit a placement on the mock worker and report the sandbox ready.
    fn run(&self, job_id: JobId, epoch: u64) {
        self.log
            .append_placement(
                TERM,
                PlacementRecord::assigned(job_id, WORKER, Attempt(1), PlacementEpoch(epoch), 0, 0),
            )
            .expect("placement");
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(epoch),
            ready: true,
            control_endpoint: "unix:///run/rvisor/w.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });
    }

    fn create_running(&self, body: &str) -> JobId {
        let (status, resp) = self.post("/v1/sandboxes", body);
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.run(job, 1);
        job
    }
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    http_as(addr, None, method, path, body)
}

fn http_as(
    addr: SocketAddr,
    key: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    let body = rest.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    (status, body.trim().to_owned())
}

fn job_id_of(body: &str) -> JobId {
    let start = body.find(r#""job_id":""#).expect("job_id in body") + 10;
    let end = start + body[start..].find('"').unwrap();
    let (shard, seq) = body[start..end].split_once(':').unwrap();
    JobId::new(shard.parse().unwrap(), seq.parse().unwrap())
}

fn resume_body(job: JobId, request_id: &str) -> String {
    format!(
        r#"{{"mode":"resume","job_id":"{}:{}","manifest_digest":"{}","request_id":"{request_id}","tier":"on-demand","memory_mib":64}}"#,
        job.shard,
        job.sequence,
        manifest_hex()
    )
}

#[test]
fn stop_snapshot_routes_to_the_worker_and_resume_keeps_the_job_on_its_remembered_worker() {
    let stack = Stack::start();
    let job = stack.create_running(
        r#"{"request_id":"00000000000000000000000000000001","tier":"spot","preemption_outcome":"stop","memory_mib":300}"#,
    );

    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&format!(r#""manifest_digest":"{}""#, manifest_hex())),
        "{body}"
    );
    assert!(
        body.contains(&format!(r#""snapshot_id":"{}""#, manifest_hex())),
        "{body}"
    );
    assert!(body.contains(r#""mode":"stop""#), "{body}");
    assert_eq!(
        stack.worker.snapshots.lock().unwrap().as_slice(),
        &[SnapshotRequest {
            leader_term: TERM,
            lease_term: LeaseTerm(11),
            job_id: job,
            epoch: PlacementEpoch(1),
            mode: SnapshotMode::Stop,
            parts: SnapshotParts::FS_AND_MEMORY,
        }]
    );

    // The API committed the stop before answering: the job is stopped, not live, not exited.
    let q = stack.log.query_job(job);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    let (_, view) = stack.get(&format!("/v1/sandboxes/{}:{}", job.shard, job.sequence));
    assert!(view.contains(r#""state":"stopped""#), "{view}");

    // The worker's own report of the same stop is a duplicate.
    let reported = stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
            },
        )
        .unwrap();
    assert!(matches!(reported, ExitOutcome::Deduplicated { .. }));

    // A stopped job cannot be fork-snapshotted, while retrying `mode: "stop"` is idempotent
    // and returns the recorded `last_snapshot` without calling the worker again.
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
        r#"{"mode":"fork"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("is stopped"), "{body}");

    let snaps_before_retry = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_hex()), "{body}");
    assert_eq!(
        stack.worker.snapshots.lock().unwrap().len(),
        snaps_before_retry
    );

    // Two resumes sent at once: exactly one runs.
    let barrier = Arc::new(Barrier::new(2));
    let addr = stack.api.local_addr();
    let racers: Vec<_> = [
        "000000000000000000000000000000a1",
        "000000000000000000000000000000a2",
    ]
    .into_iter()
    .map(|rid| {
        let b = Arc::clone(&barrier);
        let body = resume_body(job, rid);
        thread::spawn(move || {
            b.wait();
            (rid, http(addr, "POST", "/v1/sandboxes", &body))
        })
    })
    .collect();
    let mut results: Vec<_> = racers.into_iter().map(|h| h.join().unwrap()).collect();
    results.sort_by_key(|(_, (status, _))| *status);
    let [(winner, (s1, b1)), (loser, (s2, b2))] = results.try_into().unwrap();
    assert_eq!((s1, s2), (201, 409), "{b1} / {b2}");
    assert_eq!(job_id_of(&b1), job);
    assert!(b2.contains("already live"), "{b2}");

    // Retries of either never start a second incarnation.
    let (status, body) = stack.post("/v1/sandboxes", &resume_body(job, winner));
    assert_eq!((status, job_id_of(&body)), (200, job), "{body}");
    let (status, body) = stack.post("/v1/sandboxes", &resume_body(job, loser));
    assert_eq!(status, 409, "{body}");

    // The resume names the manifest, keeps the job's tier and limits, and asks for its worker.
    let q = stack.log.query_job(job);
    assert_eq!(q.state, JobState::Pending);
    let r = q.create_request.unwrap();
    assert_eq!(r.flags.mode(), CreateMode::Resume);
    assert_eq!(r.manifest_digest, MANIFEST);
    assert_eq!(r.affinity_hint.worker_id, WORKER);
    assert_eq!(r.flags.tier().unwrap(), JobTier::Spot);
    assert_eq!(r.memory_mib, 300);
}

#[test]
fn fork_snapshot_keeps_running_and_clone_gets_a_new_job_once_per_request() {
    let stack = Stack::start();
    let job = stack.create_running(r#"{"request_id":"00000000000000000000000000000002"}"#);

    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
        "",
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""mode":"fork""#), "{body}");
    assert_eq!(stack.log.query_job(job).state, JobState::Running);

    let clone = format!(
        r#"{{"mode":"clone","manifest_digest":"{}","request_id":"000000000000000000000000000000c1"}}"#,
        manifest_hex()
    );
    let (status, body) = stack.post("/v1/sandboxes", &clone);
    assert_eq!(status, 201, "{body}");
    let cloned = job_id_of(&body);
    assert_ne!(cloned, job);
    let r = stack.log.query_job(cloned).create_request.unwrap();
    assert_eq!(
        (r.flags.mode(), r.manifest_digest),
        (CreateMode::Create, MANIFEST)
    );

    let (status, body) = stack.post("/v1/sandboxes", &clone);
    assert_eq!((status, job_id_of(&body)), (200, cloned), "{body}");
    assert_eq!(stack.log.list_jobs().len(), 2);

    let (status, body) = stack.post("/v1/sandboxes", r#"{"mode":"clone"}"#);
    assert_eq!(status, 400, "{body}");

    // Resuming a job that is still running is refused.
    let (status, body) = stack.post(
        "/v1/sandboxes",
        &resume_body(job, "000000000000000000000000000000c2"),
    );
    assert_eq!(status, 409, "{body}");
}

#[test]
fn cancel_of_a_stopped_job_commits_a_terminal_exit_without_a_worker() {
    let stack = Stack::start();
    let job = stack.create_running(r#"{"request_id":"00000000000000000000000000000003"}"#);
    let path = format!("/v1/sandboxes/{}:{}", job.shard, job.sequence);
    let (status, _) = stack.post(&format!("{path}/snapshot"), r#"{"mode":"stop"}"#);
    assert_eq!(status, 200);

    let (status, body) = stack.post(&format!("{path}/terminate"), "{}");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""status":"delivered""#), "{body}");
    assert!(stack.worker.terminates.lock().unwrap().is_empty());
    let (_, view) = stack.get(&path);
    assert!(view.contains(r#""state":"exited""#), "{view}");
    assert!(view.contains(r#""reason":"killed""#), "{view}");

    let (status, body) = stack.post(&format!("{path}/terminate"), "{}");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""status":"already_exited""#), "{body}");

    // A cancelled job is an exited job: an explicit resume by id is still accepted, and a
    // terminate of the resumed incarnation goes to its worker at the new epoch.
    let (status, body) = stack.post(
        "/v1/sandboxes",
        &resume_body(job, "000000000000000000000000000000d1"),
    );
    assert_eq!(status, 201, "{body}");
    stack.run(job, 2);
    let (status, body) = stack.post(&format!("{path}/terminate"), "{}");
    assert_eq!(status, 200, "{body}");
    let terms = stack.worker.terminates.lock().unwrap();
    assert_eq!(terms.len(), 1);
    assert_eq!(terms[0].epoch, PlacementEpoch(2));
}

#[test]
fn snapshot_refusals_map_to_http_errors() {
    let stack = Stack::start();
    let (status, _) = stack.post("/v1/sandboxes/0:99/snapshot", "");
    assert_eq!(status, 404);

    let (status, body) = stack.post(
        "/v1/sandboxes",
        r#"{"request_id":"00000000000000000000000000000004"}"#,
    );
    assert_eq!(status, 201);
    let pending = job_id_of(&body);
    let path = format!(
        "/v1/sandboxes/{}:{}/snapshot",
        pending.shard, pending.sequence
    );
    let (status, body) = stack.post(&path, "");
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("is pending"), "{body}");

    let (status, _) = stack.post(&path, r#"{"mode":"pass"}"#);
    assert_eq!(status, 501);
    let (status, _) = stack.post(&path, r#"{"mode":"later"}"#);
    assert_eq!(status, 400);

    stack.run(pending, 1);
    for (worker_status, http_status, error) in [
        (SnapshotStatus::StaleTerm, 409, "stale_term"),
        (SnapshotStatus::AlreadyExited, 409, "not_running"),
        (SnapshotStatus::Failed, 500, "snapshot_failed"),
    ] {
        stack.worker.set_status(worker_status);
        let (status, body) = stack.post(&path, r#"{"mode":"stop"}"#);
        assert_eq!(status, http_status, "{body}");
        assert!(body.contains(error), "{body}");
    }
    // Nothing was committed for the refused stops.
    assert_eq!(stack.log.query_job(pending).state, JobState::Running);
}

#[test]
fn rvrp_snapshot_resume_and_clone() {
    let stack = Stack::start();
    let job = stack.create_running(r#"{"request_id":"00000000000000000000000000000005"}"#);
    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    let snap = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_shard: job.shard,
                job_seq: job.sequence,
                mode: RpcSnapshotMode::Stop,
            },
            &opts,
        )
        .expect("snapshot");
    assert_eq!(snap.manifest_digest, MANIFEST);
    assert_eq!(snap.captured_parts, SnapshotParts::FS_AND_MEMORY.0);

    let restore = |mode, request_id: u8, shard, seq| RestoreSandboxRequest {
        request_id: [request_id; 16],
        manifest_digest: MANIFEST,
        mode,
        job_shard: shard,
        job_seq: seq,
        tier: RpcTier::OnDemand,
        preemption: RpcPreemption::Move,
        wait_ready: false,
        cpu_millis: 0,
        memory_mib: 0,
        name: String::new(),
    };
    let resumed = client
        .restore_sandbox(
            &restore(RestoreMode::Resume, 0xe1, job.shard, job.sequence),
            &opts,
        )
        .expect("resume");
    assert_eq!(
        (resumed.job_shard, resumed.job_seq),
        (job.shard, job.sequence)
    );
    let again = client
        .restore_sandbox(
            &restore(RestoreMode::Resume, 0xe2, job.shard, job.sequence),
            &opts,
        )
        .unwrap_err();
    assert_eq!(again.code, StatusCode::AlreadyExists, "{again:?}");

    let cloned = client
        .restore_sandbox(&restore(RestoreMode::Clone, 0xe3, 0, 0), &opts)
        .expect("clone");
    assert_ne!(cloned.job_seq, job.sequence);
    let retry = client
        .restore_sandbox(&restore(RestoreMode::Clone, 0xe3, 0, 0), &opts)
        .expect("clone retry");
    assert!(retry.deduplicated);
    assert_eq!(retry.job_seq, cloned.job_seq);

    let missing = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_shard: 0,
                job_seq: 999,
                mode: RpcSnapshotMode::Fork,
            },
            &opts,
        )
        .unwrap_err();
    assert_eq!(missing.code, StatusCode::NotFound);
}

fn restore_body(mode: &str, manifest: &[u8; 32], request_id: u8, extra: &str) -> String {
    format!(
        r#"{{"mode":"{mode}","manifest_digest":"{}","request_id":"{}"{extra}}}"#,
        hex(manifest),
        &hex(&[request_id; 32])[..32]
    )
}

fn job_field(job: JobId) -> String {
    format!(r#","job_id":"{}:{}""#, job.shard, job.sequence)
}

#[test]
fn http_restore_from_another_tenants_manifest_is_404_like_an_unknown_one() {
    let stack = Stack::start_with(true);
    let (m_a, m_b, unknown) = ([0xa1; 32], [0xb2; 32], [0xee; 32]);
    let job_a = stack.snapshot_as(KEY_A, 0x01, "fork", m_a);
    let job_b = stack.snapshot_as(KEY_B, 0x02, "stop", m_b);
    let jobs_before = stack.log.list_jobs().len();

    // B cannot snapshot A's sandbox, and gets no manifest out of trying.
    let (status, body) = stack.post_as(
        KEY_B,
        &format!("/v1/sandboxes/{}:{}/snapshot", job_a.shard, job_a.sequence),
        "",
    );
    assert_eq!(status, 404, "{body}");
    assert!(!body.contains(&hex(&m_a)), "{body}");

    // B naming A's manifest gets exactly what B naming a manifest nobody has gets, on every
    // way a create can carry one: clone, plain create, and a resume of B's own stopped job.
    for (mode, extra) in [
        ("clone", String::new()),
        ("create", String::new()),
        ("resume", job_field(job_b)),
    ] {
        let foreign = stack.post_as(
            KEY_B,
            "/v1/sandboxes",
            &restore_body(mode, &m_a, 0x10, &extra),
        );
        let missing = stack.post_as(
            KEY_B,
            "/v1/sandboxes",
            &restore_body(mode, &unknown, 0x11, &extra),
        );
        assert_eq!(foreign.0, 404, "{mode}: {}", foreign.1);
        assert!(
            foreign.1.contains(r#""error":"not_found""#),
            "{}",
            foreign.1
        );
        assert_eq!(
            foreign.1.replace(&hex(&m_a), "<digest>"),
            missing.1.replace(&hex(&unknown), "<digest>"),
            "{mode}: a foreign manifest must read like an unknown one"
        );
    }
    assert_eq!(stack.log.list_jobs().len(), jobs_before);
    let q = stack.log.query_job(job_b);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(q.create_request.unwrap().manifest_digest, [0u8; 32]);

    // A resume of a stopped sandbox with no `last_snapshot` has to name a manifest; `job_b`
    // has `last_snapshot == Some(m_b)` (tested below and in `phase2_endpoints.rs`).
    let (status, body) = stack.post_as(
        KEY_B,
        "/v1/sandboxes",
        r#"{"request_id":"00000000000000000000000000000099"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let no_snap_job = job_id_of(&body);
    stack.run(no_snap_job, 1);
    stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: no_snap_job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
            },
        )
        .unwrap();
    let (status, body) = stack.post_as(
        KEY_B,
        "/v1/sandboxes",
        &format!(r#"{{"mode":"resume"{}}}"#, job_field(no_snap_job)),
    );
    assert_eq!(status, 400, "{body}");

    // The admin key does not lift the rule: the job's own tenant must own the manifest.
    let tenant = |id: u64| format!(r#","tenant_id":{id}"#);
    for (extra, expected) in [
        (tenant(TENANT_B), 404),
        (String::new(), 404),
        (tenant(TENANT_A), 201),
    ] {
        let (status, body) = stack.post_as(
            ADMIN_KEY,
            "/v1/sandboxes",
            &restore_body("clone", &m_a, 0x20 + expected as u8, &extra),
        );
        assert_eq!(status, expected, "admin clone{extra}: {body}");
    }
    let (status, body) = stack.post_as(
        ADMIN_KEY,
        "/v1/sandboxes",
        &restore_body("resume", &m_a, 0x30, &job_field(job_b)),
    );
    assert_eq!(
        status, 404,
        "admin resume of B's job from A's manifest: {body}"
    );

    // Owners restore from their own manifests, through any API front on the same log: the
    // record is in the log, so a front started later (a restart, another replica) agrees.
    let replica = start_api(stack.log_server.local_addr(), true);
    for addr in [stack.api.local_addr(), replica.local_addr()] {
        let rid = addr.port() as u8;
        let (status, body) = http_as(
            addr,
            Some(KEY_A),
            "POST",
            "/v1/sandboxes",
            &restore_body("clone", &m_a, rid, ""),
        );
        assert!(status == 201 || status == 200, "{body}");
        let cloned = stack
            .log
            .query_job(job_id_of(&body))
            .create_request
            .unwrap();
        assert_eq!((cloned.tenant_id, cloned.manifest_digest), (TENANT_A, m_a));
        let (status, body) = http_as(
            addr,
            Some(KEY_B),
            "POST",
            "/v1/sandboxes",
            &restore_body("clone", &m_a, rid, ""),
        );
        assert_eq!(status, 404, "{body}");
    }
    let (status, body) = http_as(
        replica.local_addr(),
        Some(KEY_B),
        "POST",
        "/v1/sandboxes",
        &restore_body("resume", &m_b, 0x40, &job_field(job_b)),
    );
    assert_eq!(status, 201, "{body}");
    let resumed = stack.log.query_job(job_b).create_request.unwrap();
    assert_eq!(
        (resumed.tenant_id, resumed.manifest_digest),
        (TENANT_B, m_b)
    );
}

#[test]
fn rvrp_restore_from_another_tenants_manifest_is_not_found_like_an_unknown_one() {
    let stack = Stack::start_with(true);
    let (m_a, m_b, unknown) = ([0xa1; 32], [0xb2; 32], [0xee; 32]);
    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let client = EdgeServiceClient::new(conn);
    let opts = |key: &str| CallOptions::with_auth(key).with_deadline(Duration::from_secs(5));

    // Snapshots are taken over RVRP too, so the owner is recorded on this path as well.
    let snapshot = |key: &str, request_id: u8, mode, manifest: [u8; 32]| {
        let (status, resp) = stack.post_as(
            key,
            "/v1/sandboxes",
            &format!(r#"{{"request_id":"{}"}}"#, &hex(&[request_id; 32])[..32]),
        );
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        stack.run(job, 1);
        stack.worker.set_manifest(manifest);
        let snap = client
            .snapshot_sandbox(
                &SnapshotSandboxRequest {
                    job_shard: job.shard,
                    job_seq: job.sequence,
                    mode,
                },
                &opts(key),
            )
            .expect("snapshot");
        assert_eq!(snap.manifest_digest, manifest);
        job
    };
    let job_a = snapshot(KEY_A, 0x01, RpcSnapshotMode::Fork, m_a);
    let job_b = snapshot(KEY_B, 0x02, RpcSnapshotMode::Stop, m_b);
    let jobs_before = stack.log.list_jobs().len();

    let foreign_snapshot = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_shard: job_a.shard,
                job_seq: job_a.sequence,
                mode: RpcSnapshotMode::Fork,
            },
            &opts(KEY_B),
        )
        .unwrap_err();
    assert_eq!(foreign_snapshot.code, StatusCode::NotFound);

    let restore = |mode, manifest: [u8; 32], request_id: u8, job: JobId| RestoreSandboxRequest {
        request_id: [request_id; 16],
        manifest_digest: manifest,
        mode,
        job_shard: job.shard,
        job_seq: job.sequence,
        tier: RpcTier::OnDemand,
        preemption: RpcPreemption::Move,
        wait_ready: false,
        cpu_millis: 0,
        memory_mib: 0,
        name: String::new(),
    };
    for (mode, job) in [
        (RestoreMode::Clone, JobId::ZERO),
        (RestoreMode::Resume, job_b),
    ] {
        let foreign = client
            .restore_sandbox(&restore(mode, m_a, 0x10, job), &opts(KEY_B))
            .unwrap_err();
        let missing = client
            .restore_sandbox(&restore(mode, unknown, 0x11, job), &opts(KEY_B))
            .unwrap_err();
        assert_eq!(foreign.code, StatusCode::NotFound, "{foreign:?}");
        assert_eq!(missing.code, StatusCode::NotFound, "{missing:?}");
        assert_eq!(
            foreign.message.replace(&hex(&m_a), "<digest>"),
            missing.message.replace(&hex(&unknown), "<digest>")
        );
    }
    // On RVRP the admin key creates in the default tenant, which owns neither manifest.
    let admin = client
        .restore_sandbox(
            &restore(RestoreMode::Clone, m_a, 0x12, JobId::ZERO),
            &opts(ADMIN_KEY),
        )
        .unwrap_err();
    assert_eq!(admin.code, StatusCode::NotFound, "{admin:?}");
    assert_eq!(stack.log.list_jobs().len(), jobs_before);

    let cloned = client
        .restore_sandbox(
            &restore(RestoreMode::Clone, m_a, 0x13, JobId::ZERO),
            &opts(KEY_A),
        )
        .expect("owner clones");
    let cloned = stack
        .log
        .query_job(JobId::new(cloned.job_shard, cloned.job_seq))
        .create_request
        .unwrap();
    assert_eq!((cloned.tenant_id, cloned.manifest_digest), (TENANT_A, m_a));
    let resumed = client
        .restore_sandbox(
            &restore(RestoreMode::Resume, m_b, 0x14, job_b),
            &opts(KEY_B),
        )
        .expect("owner resumes");
    assert_eq!(
        (resumed.job_shard, resumed.job_seq),
        (job_b.shard, job_b.sequence)
    );
}

#[test]
fn stop_the_log_does_not_record_is_an_error_that_names_the_manifest() {
    let stack = Stack::start();
    let job = stack.create_running(r#"{"request_id":"00000000000000000000000000000006"}"#);
    // A move is open: the log takes `Moved` as the source half of the move, not as a stop.
    stack
        .log
        .append_placement(
            TERM,
            PlacementRecord {
                kind: PlacementKind::MoveIntent,
                ..PlacementRecord::assigned(job, WORKER + 1, Attempt(1), PlacementEpoch(2), 0, 0)
            },
        )
        .expect("open move intent");

    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("stop_not_recorded"), "{body}");
    assert!(body.contains(&manifest_hex()), "{body}");
    assert_ne!(stack.log.query_job(job).state, JobState::Exited);
}

#[test]
fn terminate_that_meets_a_racing_stop_cancels_it() {
    for worker_answer in [TerminateStatus::AlreadyExited, TerminateStatus::NotFound] {
        let stack = Stack::start();
        let job = stack.create_running(r#"{"request_id":"00000000000000000000000000000007"}"#);
        let path = format!("/v1/sandboxes/{}:{}", job.shard, job.sequence);

        // The stop's kill lands first: by the time the worker answers the terminate, the
        // job's exit is the stop's `Moved`.
        let log = stack.log.clone();
        *stack.worker.on_terminate.lock().unwrap() = Some(Box::new(move |req| {
            log.append_exit(
                TERM,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: req.job_id,
                    reason: ExitReason::Moved,
                    worker_id: WORKER,
                    epoch: req.epoch,
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 1,
                },
            )
            .expect("stop recorded");
            worker_answer
        }));

        let (status, body) = stack.post(&format!("{path}/terminate"), "{}");
        assert_eq!(status, 200, "{worker_answer:?}: {body}");
        let (_, view) = stack.get(&path);
        assert!(
            view.contains(r#""state":"exited""#),
            "{worker_answer:?}: {view}"
        );
        assert!(
            view.contains(r#""reason":"killed""#),
            "{worker_answer:?}: {view}"
        );
    }
}

#[test]
fn a_bare_job_cannot_be_resumed_on_either_protocol() {
    let stack = Stack::start_with(true);
    let (status, body) = stack.post_as(
        ADMIN_KEY,
        "/v1/sandboxes",
        &format!(
            r#"{{"runtime":"bare","spec_digest":"{}","memory_mib":64}}"#,
            hex(&[0x5c; 32])
        ),
    );
    assert_eq!(status, 201, "{body}");
    let job = job_id_of(&body);
    let jobs_before = stack.log.list_jobs().len();

    let (status, body) = stack.post_as(
        ADMIN_KEY,
        "/v1/sandboxes",
        &restore_body("resume", &MANIFEST, 0x50, &job_field(job)),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("cannot be resumed"), "{body}");

    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let err = EdgeServiceClient::new(conn)
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: [0x51; 16],
                manifest_digest: MANIFEST,
                mode: RestoreMode::Resume,
                job_shard: job.shard,
                job_seq: job.sequence,
                tier: RpcTier::OnDemand,
                preemption: RpcPreemption::Move,
                wait_ready: false,
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            },
            &CallOptions::with_auth(ADMIN_KEY).with_deadline(Duration::from_secs(5)),
        )
        .unwrap_err();
    assert_eq!(err.code, StatusCode::InvalidArgument, "{err:?}");
    assert_eq!(stack.log.list_jobs().len(), jobs_before);
}

#[test]
fn snapshot_returns_503_without_touching_worker_when_shard_is_v1() {
    let stack = Stack::start_with_version(false, SHARD_SM_VERSION_V1);
    let job = stack.create_running("{}");
    let path = format!("/v1/sandboxes/{}:{}/snapshot", job.shard, job.sequence);

    for mode in ["fork", "stop"] {
        let (status, body) = stack.post(&path, &format!(r#"{{"mode":"{mode}"}}"#));
        assert_eq!(
            status, 503,
            "expected 503 for v1 shard ({mode}), got {status}: {body}"
        );
    }
    assert!(
        stack.worker.snapshots.lock().unwrap().is_empty(),
        "v1 capability gate must refuse snapshot before contacting the worker"
    );
}
