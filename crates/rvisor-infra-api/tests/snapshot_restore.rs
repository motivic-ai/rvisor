#![forbid(unsafe_code)]

//! Sandboxes from snapshots through the API: snapshot routing to the hosting worker, resume
//! (same job id, remembered worker first) and clone (new job id) from a manifest, the
//! double-resume refusal, idempotent retries, and what resume and cancel mean for a stopped
//! job (last exit `Moved`). A manifest belongs to the tenant whose job was snapshotted: the
//! owner is recorded in the log, and another tenant's manifest answers like an unknown one.
//! HTTP and `RVRP`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Mutex};
use std::thread;
use std::time::Duration;

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry, TierQuota,
};
use rvisor_infra_log::rpc::{
    ControlMessage, WorkerSummary, read_control_frame, write_control_frame,
};
use rvisor_infra_log::{ExitOutcome, JobState, LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, BlobClass, BlobId, BlobTag, CreateMode, ExitReason, ExitRecord, FrameHeader,
    HashAlgorithm, HostArch, JobId, JobTier, LeaderTerm, LeaseTerm, PlacementEpoch, PlacementKind,
    PlacementRecord, RECORD_VERSION, SnapshotMode, SnapshotParts, SnapshotRequest,
    SnapshotResponse, SnapshotStatus, TerminateRequest, TerminateResponse, TerminateStatus,
    WorkerMessage,
};
use rvisor_rpc::edge::{
    CreateSandboxRequest, EdgeServiceClient, GetSandboxRequest, JobTier as RpcTier,
    ListSandboxesRequest, PreemptionOutcome as RpcPreemption, RestoreMode, RestoreSandboxRequest,
    SandboxExitReason, SandboxState, SnapshotMode as RpcSnapshotMode, SnapshotSandboxRequest,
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

fn snap_id_of(digest: &[u8; 32]) -> String {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.snapshot-id.v1\0");
    ctx.update(digest);
    let hash = ctx.finish();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&hash.as_ref()[..16]);
    rvisor_common::id::format_opaque_id_from_bytes(rvisor_common::id::ID_PREFIX_SNAP, &bytes)
}

fn manifest_snap_id() -> String {
    snap_id_of(&MANIFEST)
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
    vivid_view: Arc<Mutex<(Option<String>, [u8; 32])>>,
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
        let vivid_view: Arc<Mutex<(Option<String>, [u8; 32])>> =
            Arc::new(Mutex::new((None, [0; 32])));
        let on_terminate: Arc<Mutex<Option<OnTerminate>>> = Arc::new(Mutex::new(None));
        let (snaps, terms, st, stop_c, manifest_c, vivid_view_c, on_term) = (
            Arc::clone(&snapshots),
            Arc::clone(&terminates),
            Arc::clone(&status),
            Arc::clone(&stop),
            Arc::clone(&manifest),
            Arc::clone(&vivid_view),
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
                let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                    continue;
                };
                let mut full = hdr_buf.to_vec();
                let mut payload = vec![0u8; hdr.payload_len as usize];
                if stream.read_exact(&mut payload).is_err() {
                    continue;
                }
                full.extend_from_slice(&payload);
                let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                    continue;
                };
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
                            vivid_cpu_tag: if committed {
                                vivid_view_c.lock().unwrap().0.clone()
                            } else {
                                None
                            },
                            vivid_machine_view_digest: if committed {
                                vivid_view_c.lock().unwrap().1
                            } else {
                                [0; 32]
                            },
                        })
                    }
                    WorkerMessage::ExecRequest(req) if req.exec.argv == ["hostname"] => {
                        WorkerMessage::ExecResponse(rvisor_protocol::WorkerExecResponse {
                            job_id: req.job_id,
                            result: rvisor_protocol::RuntimeExecResult::Exited {
                                exit_code: 0,
                                stdout: req.job_id.to_string().into_bytes(),
                                stderr: Vec::new(),
                            },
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
            vivid_view,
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

    fn set_vivid_view(&self, cpu_tag: Option<String>, machine_view_digest: [u8; 32]) {
        *self.vivid_view.lock().unwrap() = (cpu_tag, machine_view_digest);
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
        let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
        let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");
        let worker = MockWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: WORKER,
            identity: "worker-42".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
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

    fn post_idem(&self, path: &str, idem_key: &str, body: &str) -> (u16, String) {
        http_idem(
            self.api.local_addr(),
            None,
            "POST",
            path,
            Some(idem_key),
            body,
        )
    }

    fn post_as(&self, key: &str, path: &str, body: &str) -> (u16, String) {
        http_as(self.api.local_addr(), Some(key), "POST", path, body)
    }

    fn post_as_idem(&self, key: &str, path: &str, idem_key: &str, body: &str) -> (u16, String) {
        http_idem(
            self.api.local_addr(),
            Some(key),
            "POST",
            path,
            Some(idem_key),
            body,
        )
    }

    /// Create a sandbox as `key`, run it, and snapshot it (`mode`) to `manifest`.
    fn snapshot_as(&self, key: &str, request_id: u8, mode: &str, manifest: [u8; 32]) -> JobId {
        let idem = hex(&[request_id; 32])[..32].to_owned();
        let (status, resp) = self.post_as_idem(key, "/v1/sandboxes", &idem, "{}");
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.run(job, 1);
        self.worker.set_manifest(manifest);
        let (status, resp) = self.post_as(
            key,
            &format!("/v1/sandboxes/{}/snapshot", job),
            &format!(r#"{{"mode":"{mode}"}}"#),
        );
        assert_eq!(status, 200, "{resp}");
        assert!(resp.contains(&snap_id_of(&manifest)), "{resp}");
        job
    }

    fn get(&self, path: &str) -> (u16, String) {
        http(self.api.local_addr(), "GET", path, "")
    }

    /// Commit a placement on the mock worker and report the sandbox ready.
    fn run(&self, job_id: JobId, epoch: u64) {
        run_job(&self.log, job_id, epoch);
    }

    fn create_running(&self, body: &str) -> JobId {
        let (status, resp) = self.post("/v1/sandboxes", body);
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.run(job, 1);
        job
    }

    fn create_running_idem(&self, idem_key: &str, body: &str) -> JobId {
        let (status, resp) = self.post_idem("/v1/sandboxes", idem_key, body);
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.run(job, 1);
        job
    }
}

fn http(addr: SocketAddr, method: &str, path: &str, body: &str) -> (u16, String) {
    http_as(addr, None, method, path, body)
}

fn http_with_headers_idem(
    addr: SocketAddr,
    key: Option<&str>,
    method: &str,
    path: &str,
    idem_key: Option<&str>,
    body: &str,
) -> (u16, String, String) {
    let mut s = TcpStream::connect(addr).expect("connect api");
    s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    let auth = key.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    let idem = idem_key.map_or(String::new(), |k| format!("Idempotency-Key: {k}\r\n"));
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: x\r\n{auth}{idem}Accept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    s.write_all(req.as_bytes()).unwrap();
    let mut reader = BufReader::new(s);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let status = line.split_whitespace().nth(1).unwrap().parse().unwrap();
    let mut rest = String::new();
    reader.read_to_string(&mut rest).unwrap();
    let (headers, body) = rest.split_once("\r\n\r\n").unwrap_or((rest.as_str(), ""));
    (status, headers.to_owned(), body.trim().to_owned())
}

fn http_with_headers(
    addr: SocketAddr,
    key: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String, String) {
    http_with_headers_idem(addr, key, method, path, None, body)
}

fn http_as(
    addr: SocketAddr,
    key: Option<&str>,
    method: &str,
    path: &str,
    body: &str,
) -> (u16, String) {
    let (status, _, body) = http_with_headers_idem(addr, key, method, path, None, body);
    (status, body)
}

fn http_idem(
    addr: SocketAddr,
    key: Option<&str>,
    method: &str,
    path: &str,
    idem_key: Option<&str>,
    body: &str,
) -> (u16, String) {
    let (status, _, body) = http_with_headers_idem(addr, key, method, path, idem_key, body);
    (status, body)
}

fn job_id_of(body: &str) -> JobId {
    let start = body.find(r#""job_id":""#).expect("job_id in body") + 10;
    let end = start + body[start..].find('"').unwrap();
    body[start..end].parse::<JobId>().expect("job id text")
}

fn resume_path(job: JobId) -> String {
    format!("/v1/sandboxes/{job}/resume")
}

fn clone_path(digest: &[u8; 32]) -> String {
    format!("/v1/snapshots/{}/clone", snap_id_of(digest))
}

fn idem_of(byte: u8) -> String {
    hex(&[byte; 32])[..32].to_owned()
}

fn derive_idem_request_id(tenant_id: u64, route: &str, key: &str) -> [u8; 16] {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"rvisor.idempotency-key.v1\0");
    ctx.update(&tenant_id.to_le_bytes());
    ctx.update(route.as_bytes());
    ctx.update(b"\0");
    ctx.update(key.as_bytes());
    let digest = ctx.finish();
    let mut out = [0u8; 16];
    out.copy_from_slice(&digest.as_ref()[..16]);
    out
}

#[test]
fn stop_snapshot_routes_to_the_worker_and_resume_keeps_the_job_on_its_remembered_worker() {
    let stack = Stack::start();
    let job = stack.create_running_idem(
        "00000000000000000000000000000001",
        r#"{"tier":"spot","preemption_outcome":"stop","ram_mib":300}"#,
    );

    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}/snapshot", job),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(!body.contains("manifest_digest"), "{body}");
    assert!(
        body.contains(&format!(r#""snapshot_id":"{}""#, manifest_snap_id())),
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
    let (_, view) = stack.get(&format!("/v1/sandboxes/{}", job));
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    assert!(matches!(reported, ExitOutcome::Deduplicated { .. }));

    // A stopped job cannot be fork-snapshotted, while retrying `mode: "stop"` is idempotent
    // and returns the recorded `last_snapshot` without calling the worker again.
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}/snapshot", job),
        r#"{"mode":"fork"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("is stopped"), "{body}");

    let snaps_before_retry = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}/snapshot", job),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");
    assert_eq!(
        stack.worker.snapshots.lock().unwrap().len(),
        snaps_before_retry
    );

    // Two resumes sent at once: exactly one runs.
    let barrier = Arc::new(Barrier::new(2));
    let addr = stack.api.local_addr();
    let rpath = resume_path(job);
    let rbody = format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id());
    let racers: Vec<_> = [
        "000000000000000000000000000000a1",
        "000000000000000000000000000000a2",
    ]
    .into_iter()
    .map(|rid| {
        let b = Arc::clone(&barrier);
        let p = rpath.clone();
        let body = rbody.clone();
        thread::spawn(move || {
            b.wait();
            (rid, http_idem(addr, None, "POST", &p, Some(rid), &body))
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
    let (status, body) = stack.post_idem(&rpath, winner, &rbody);
    assert_eq!((status, job_id_of(&body)), (200, job), "{body}");
    let (status, body) = stack.post_idem(&rpath, loser, &rbody);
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
    let job = stack.create_running_idem("00000000000000000000000000000002", "{}");

    let (status, body) = stack.post(&format!("/v1/sandboxes/{}/snapshot", job), "");
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""mode":"fork""#), "{body}");
    assert_eq!(stack.log.query_job(job).state, JobState::Running);

    let cpath = clone_path(&MANIFEST);
    let clone_key = "000000000000000000000000000000c1";
    let (status, body) = stack.post_idem(&cpath, clone_key, "{}");
    assert_eq!(status, 201, "{body}");
    let cloned = job_id_of(&body);
    assert_ne!(cloned, job);
    let r = stack.log.query_job(cloned).create_request.unwrap();
    assert_eq!(
        (r.flags.mode(), r.manifest_digest),
        (CreateMode::Create, MANIFEST)
    );

    let (status, body) = stack.post_idem(&cpath, clone_key, "{}");
    assert_eq!((status, job_id_of(&body)), (200, cloned), "{body}");
    assert_eq!(stack.log.list_jobs().len(), 2);

    // Cold-create rejects legacy `mode` field.
    let (status, body) = stack.post("/v1/sandboxes", r#"{"mode":"clone"}"#);
    assert_eq!(status, 400, "{body}");

    // Resuming a job that is still running is refused.
    let (status, body) = stack.post_idem(
        &resume_path(job),
        "000000000000000000000000000000c2",
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(status, 409, "{body}");
}

/// Issue #2022: `POST /v1/sandboxes/<id>/fork` is one child and one owned manifest, whichever
/// way it is retried.
#[test]
fn fork_makes_one_child_and_one_owned_manifest_however_it_is_retried() {
    let stack = Stack::start_with(true);
    let (m1, m2) = ([0xf1; 32], [0xf2; 32]);
    let (status, body) = stack.post_as_idem(
        KEY_A,
        "/v1/sandboxes",
        "000000000000000000000000000000f0",
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    let parent = job_id_of(&body);
    stack.run(parent, 1);
    let fork_path = format!("/v1/sandboxes/{parent}/fork");
    let fork_key = "000000000000000000000000000000f1";
    let fork_body = r#"{"tier":"spot"}"#;
    let owned = |m: &[u8; 32]| stack.log.manifest_owned(TENANT_A, m);
    let snapshots = || stack.worker.snapshots.lock().unwrap().len();

    // Refused before the worker is asked: a bad tier, a field a create takes and a fork does
    // not, another tenant's parent, an unknown parent.
    let names_a_manifest = format!(r#"{{"manifest_digest":"{}"}}"#, hex(&m1));
    for (key, path, body, expected) in [
        (KEY_A, fork_path.as_str(), r#"{"tier":"gold"}"#, 400),
        (KEY_A, fork_path.as_str(), names_a_manifest.as_str(), 400),
        (KEY_B, fork_path.as_str(), fork_body, 404),
        (
            KEY_A,
            "/v1/sandboxes/job-00000000000000z7/fork",
            fork_body,
            404,
        ),
    ] {
        let (status, resp) = stack.post_as_idem(key, path, fork_key, body);
        assert_eq!(status, expected, "{path} {body}: {resp}");
    }
    assert_eq!((snapshots(), stack.log.list_jobs().len()), (0, 1));

    stack.worker.set_manifest(m1);
    let (status, body) = stack.post_as_idem(KEY_A, &fork_path, fork_key, fork_body);
    assert_eq!(status, 201, "{body}");
    let child = job_id_of(&body);
    assert_ne!(child, parent);
    let r = stack.log.query_job(child).create_request.unwrap();
    assert_eq!(
        (r.tenant_id, r.manifest_digest, r.flags.tier().unwrap()),
        (TENANT_A, m1, JobTier::Spot)
    );
    let asked = stack.worker.snapshots.lock().unwrap()[0];
    assert_eq!((asked.job_id, asked.mode), (parent, SnapshotMode::Fork));
    // The child's create record made the manifest the tenant's: one record, and the parent,
    // which would not resume from a fork, is as it was.
    assert!(r.flags.claims_manifest() && owned(&m1));
    let p = stack.log.query_job(parent);
    assert_eq!((p.state, p.last_snapshot), (JobState::Running, None));
    assert_eq!(stack.log.query_job(child).last_snapshot, None);

    // The front that made the child remembers it: a retry pauses nothing.
    stack.worker.set_manifest(m2);
    let (status, body) = stack.post_as_idem(KEY_A, &fork_path, fork_key, fork_body);
    assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
    assert_eq!(snapshots(), 1);

    // So does another front on the same log, as a restarted one would.
    let replica = start_api(stack.log_server.local_addr(), true);
    let (status, body) = http_idem(
        replica.local_addr(),
        Some(KEY_A),
        "POST",
        &fork_path,
        Some(fork_key),
        fork_body,
    );
    assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
    assert_eq!(snapshots(), 1);
    assert!(owned(&m1) && !owned(&m2));

    // A clone the tenant makes by hand (via RVRP using the same derived request_id as a fork
    // idempotency key `0xf8`) claims nothing.
    let rpc_conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let rpc_client = EdgeServiceClient::new(rpc_conn);
    let rpc_opts = CallOptions::with_auth(KEY_A).with_deadline(Duration::from_secs(5));
    let by_hand_reply = rpc_client
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: derive_idem_request_id(TENANT_A, "/v1/sandboxes/fork", &idem_of(0xf8)),
                manifest_digest: m1,
                mode: RestoreMode::Clone,
                job_id: String::new(),
                tier: RpcTier::OnDemand,
                preemption: RpcPreemption::Move,
                wait: false,
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            },
            &rpc_opts,
        )
        .expect("clone by hand");
    let by_hand = stack.log.query_job(
        by_hand_reply
            .sandbox
            .job_id
            .parse::<JobId>()
            .expect("parse by_hand job_id"),
    );
    assert!(!by_hand.create_request.unwrap().flags.claims_manifest());

    // The tenant deletes the fork's snapshot. A retry, through the other front, returns the
    // child and gives the snapshot back to nobody.
    let (status, body) = http_as(
        stack.api.local_addr(),
        Some(KEY_A),
        "DELETE",
        &format!("/v1/snapshots/{}", snap_id_of(&m1)),
        "",
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(r#""deleted":true"#), "{body}");
    assert!(!owned(&m1));
    let (status, body) = http_idem(
        replica.local_addr(),
        Some(KEY_A),
        "POST",
        &fork_path,
        Some(fork_key),
        fork_body,
    );
    assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
    assert_eq!(snapshots(), 1);
    assert!(!owned(&m1) && !owned(&m2));
    assert_eq!(stack.log.query_job(parent).last_snapshot, None);
    let (status, body) = stack.post_as_idem(KEY_A, &clone_path(&m1), &idem_of(0xf7), "{}");
    assert_eq!(status, 404, "{body}");

    // A fork whose derived request_id collides with a non-fork create (e.g. clone by hand)
    // is a 409 request_id_conflict and makes nothing.
    let conflict = |addr, request_id: u8| {
        let key = idem_of(request_id);
        let (status, body) = http_idem(addr, Some(KEY_A), "POST", &fork_path, Some(&key), "{}");
        assert_eq!(status, 409, "{request_id:#x}: {body}");
        assert!(body.contains("request_id_conflict"), "{body}");
    };
    conflict(stack.api.local_addr(), 0xf8);
    assert_eq!((snapshots(), stack.log.list_jobs().len()), (1, 3));

    // The child stops and resumes like any other job, twice. Its record after each resume
    // still has the bit, the log's doing, and the resume claimed nothing: the deleted
    // snapshot stays deleted.
    let stop_and_resume = |epoch, request_id: u8, manifest: [u8; 32]| {
        stack.worker.set_manifest(manifest);
        stack.run(child, epoch);
        let (status, body) = stack.post_as(
            KEY_A,
            &format!("/v1/sandboxes/{child}/snapshot"),
            r#"{"mode":"stop"}"#,
        );
        assert_eq!(status, 200, "{body}");
        let resumed = rpc_client
            .restore_sandbox(
                &RestoreSandboxRequest {
                    request_id: derive_idem_request_id(
                        TENANT_A,
                        "/v1/sandboxes/fork",
                        &idem_of(request_id),
                    ),
                    manifest_digest: manifest,
                    mode: RestoreMode::Resume,
                    job_id: child.to_string(),
                    tier: RpcTier::OnDemand,
                    preemption: RpcPreemption::Move,
                    wait: false,
                    cpu_millis: 0,
                    memory_mib: 0,
                    name: String::new(),
                },
                &rpc_opts,
            )
            .expect("resume child");
        assert_eq!(resumed.sandbox.job_id, child.to_string());
        let r = stack.log.query_job(child).create_request.unwrap();
        assert_eq!(
            (r.flags.mode(), r.flags.claims_manifest(), r.manifest_digest),
            (CreateMode::Resume, true, manifest)
        );
        assert!(!owned(&m1) && owned(&manifest));
    };
    let (m3, m4) = ([0xf4; 32], [0xf5; 32]);
    stop_and_resume(1, 0xf9, m2);
    // A resume is another request: its id is not the fork's, though it landed on the child.
    conflict(stack.api.local_addr(), 0xf9);
    stop_and_resume(2, 0xfa, m3);

    // The fork's own request is still the child's after both, at the front that made it, at
    // one that was running, and at one started since. Every other request that landed on a
    // job is a conflict at each: the parent's create, the clone made by hand, both resumes.
    stack.worker.set_manifest(m4);
    let taken = snapshots();
    let restarted = start_api(stack.log_server.local_addr(), true);
    for addr in [
        stack.api.local_addr(),
        replica.local_addr(),
        restarted.local_addr(),
    ] {
        let (status, body) = http_idem(
            addr,
            Some(KEY_A),
            "POST",
            &fork_path,
            Some(fork_key),
            fork_body,
        );
        assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
        for other in [0xf8, 0xf9, 0xfa] {
            conflict(addr, other);
        }
        // The front that made them remembers every one of these and pauses the parent for
        // none. Another front takes a snapshot first for a request it does not know.
        if addr == stack.api.local_addr() {
            assert_eq!(snapshots(), taken);
        }
    }
    assert_eq!(stack.log.list_jobs().len(), 3);
    // Nobody owns what the retries snapshotted.
    assert!(!owned(&m1) && owned(&m2) && owned(&m3) && !owned(&m4));
}

/// Without tenant keys no front remembers a request, so every retry of a fork takes a snapshot
/// before its create is deduplicated. It is still one child, and only the manifest the child
/// was made from is owned.
#[test]
fn fork_retried_where_no_front_remembers_it_still_makes_one_child() {
    let stack = Stack::start();
    let (m1, m2) = ([0xd1; 32], [0xd2; 32]);
    let parent = stack.create_running_idem("000000000000000000000000000000d0", "{}");
    let tenant = stack
        .log
        .query_job(parent)
        .create_request
        .unwrap()
        .tenant_id;
    let fork_path = format!("/v1/sandboxes/{parent}/fork");
    let fork_key = "000000000000000000000000000000d1";

    stack.worker.set_manifest(m1);
    let (status, body) = stack.post_idem(&fork_path, fork_key, "{}");
    assert_eq!(status, 201, "{body}");
    let child = job_id_of(&body);

    stack.worker.set_manifest(m2);
    let replica = start_api(stack.log_server.local_addr(), false);
    for (taken, addr) in [(2, stack.api.local_addr()), (3, replica.local_addr())] {
        let (status, body) = http_idem(addr, None, "POST", &fork_path, Some(fork_key), "{}");
        assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
        assert_eq!(stack.worker.snapshots.lock().unwrap().len(), taken);
    }
    assert_eq!(stack.log.list_jobs().len(), 2);
    assert!(stack.log.manifest_owned(tenant, &m1) && !stack.log.manifest_owned(tenant, &m2));
    assert_eq!(stack.log.query_job(parent).last_snapshot, None);

    // The child stops and resumes (using the derived request_id of a fork key via RVRP).
    // The fork's request is still the child's, found from the resume's record, at each front
    // and at one started since, while the resume's request_id is a conflict on `/fork`.
    let (m3, m4) = ([0xd3; 32], [0xd4; 32]);
    stack.worker.set_manifest(m3);
    stack.run(child, 1);
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{child}/snapshot"),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let rpc_conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let rpc_client = EdgeServiceClient::new(rpc_conn);
    let resumed = rpc_client
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: derive_idem_request_id(tenant, "/v1/sandboxes/fork", &idem_of(0xd9)),
                manifest_digest: m3,
                mode: RestoreMode::Resume,
                job_id: child.to_string(),
                tier: RpcTier::OnDemand,
                preemption: RpcPreemption::Move,
                wait: false,
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            },
            &CallOptions::default().with_deadline(Duration::from_secs(5)),
        )
        .expect("resume child");
    assert_eq!(resumed.sandbox.job_id, child.to_string());
    stack.worker.set_manifest(m4);
    let restarted = start_api(stack.log_server.local_addr(), false);
    for addr in [
        stack.api.local_addr(),
        replica.local_addr(),
        restarted.local_addr(),
    ] {
        let (status, body) = http_idem(addr, None, "POST", &fork_path, Some(fork_key), "{}");
        assert_eq!((status, job_id_of(&body)), (200, child), "{body}");
        // The resume's request landed on the child too, and is not the fork's.
        let resumes_key = idem_of(0xd9);
        let (status, body) = http_idem(addr, None, "POST", &fork_path, Some(&resumes_key), "{}");
        assert_eq!(status, 409, "{body}");
        assert!(body.contains("request_id_conflict"), "{body}");
    }
    assert_eq!(stack.log.list_jobs().len(), 2);
    assert!(stack.log.manifest_owned(tenant, &m3) && !stack.log.manifest_owned(tenant, &m4));
}

/// A fork that fails leaves no child and no owned manifest, and the same request then succeeds.
#[test]
fn fork_that_fails_records_nothing_and_can_be_retried() {
    let stack = Stack::start_with(true);
    let m1 = [0xf3; 32];
    let (status, body) = stack.post_as_idem(
        KEY_A,
        "/v1/sandboxes",
        "000000000000000000000000000000e0",
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    let parent = job_id_of(&body);
    let fork_path = format!("/v1/sandboxes/{parent}/fork");
    let fork_key = "000000000000000000000000000000e1";
    let nothing_made = || {
        assert_eq!(stack.log.list_jobs().len(), 1);
        assert!(!stack.log.manifest_owned(TENANT_A, &m1));
        assert_eq!(stack.log.query_job(parent).last_snapshot, None);
    };

    // A parent that is not running yet.
    let (status, body) = stack.post_as_idem(KEY_A, &fork_path, fork_key, "{}");
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("not_running"), "{body}");
    assert!(stack.worker.snapshots.lock().unwrap().is_empty());
    nothing_made();

    // The worker refuses the snapshot.
    stack.run(parent, 1);
    stack.worker.set_manifest(m1);
    stack.worker.set_status(SnapshotStatus::Failed);
    let (status, body) = stack.post_as_idem(KEY_A, &fork_path, fork_key, "{}");
    assert_eq!(status, 500, "{body}");
    nothing_made();

    stack.worker.set_status(SnapshotStatus::Committed);
    let (status, body) = stack.post_as_idem(KEY_A, &fork_path, fork_key, "{}");
    assert_eq!(status, 201, "{body}");
    let child = stack.log.query_job(job_id_of(&body));
    assert_eq!(child.create_request.unwrap().manifest_digest, m1);
    assert!(stack.log.manifest_owned(TENANT_A, &m1));
    assert_eq!(stack.log.list_jobs().len(), 2);
}

#[test]
fn cancel_of_a_stopped_job_commits_a_terminal_exit_without_a_worker() {
    let stack = Stack::start();
    let job = stack.create_running_idem("00000000000000000000000000000003", "{}");
    let path = format!("/v1/sandboxes/{}", job);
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

    // A cancelled job ended for good: a resume by id is refused and it stays as it is.
    let (status, body) = stack.post_idem(
        &resume_path(job),
        "000000000000000000000000000000d1",
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"resume_conflict""#), "{body}");
    let (_, view) = stack.get(&path);
    assert!(view.contains(r#""state":"exited""#), "{view}");
    assert!(view.contains(r#""reason":"killed""#), "{view}");
    assert!(stack.worker.terminates.lock().unwrap().is_empty());

    // A stopped job that is resumed instead runs again, and a terminate of the resumed
    // incarnation goes to its worker at the new epoch.
    let job = stack.create_running_idem("00000000000000000000000000000004", "{}");
    let path = format!("/v1/sandboxes/{}", job);
    let (status, _) = stack.post(&format!("{path}/snapshot"), r#"{"mode":"stop"}"#);
    assert_eq!(status, 200);
    let (status, body) = stack.post_idem(
        &resume_path(job),
        "000000000000000000000000000000d2",
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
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
    let (status, _) = stack.post("/v1/sandboxes/job-0000000000000033/snapshot", "");
    assert_eq!(status, 404);

    let (status, body) = stack.post_idem("/v1/sandboxes", "00000000000000000000000000000004", "{}");
    assert_eq!(status, 201);
    let pending = job_id_of(&body);
    let path = format!("/v1/sandboxes/{}/snapshot", pending);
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
    let job = stack.create_running_idem("00000000000000000000000000000005", "{}");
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
                job_id: job.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &opts,
        )
        .expect("snapshot");
    assert_eq!(snap.manifest_digest, MANIFEST);
    assert_eq!(snap.captured_parts, SnapshotParts::FS_AND_MEMORY.0);

    let restore = |mode, request_id: u8, job_id: String| RestoreSandboxRequest {
        request_id: [request_id; 16],
        manifest_digest: MANIFEST,
        mode,
        job_id,
        tier: RpcTier::OnDemand,
        preemption: RpcPreemption::Move,
        wait: false,
        cpu_millis: 0,
        memory_mib: 0,
        name: String::new(),
    };
    let resumed = client
        .restore_sandbox(&restore(RestoreMode::Resume, 0xe1, job.to_string()), &opts)
        .expect("resume");
    assert_eq!(resumed.sandbox.job_id, job.to_string());
    let again = client
        .restore_sandbox(&restore(RestoreMode::Resume, 0xe2, job.to_string()), &opts)
        .unwrap_err();
    assert_eq!(again.code, StatusCode::AlreadyExists, "{again:?}");

    let cloned = client
        .restore_sandbox(&restore(RestoreMode::Clone, 0xe3, String::new()), &opts)
        .expect("clone");
    assert_ne!(cloned.sandbox.job_id, job.to_string());
    let retry = client
        .restore_sandbox(&restore(RestoreMode::Clone, 0xe3, String::new()), &opts)
        .expect("clone retry");
    assert!(retry.deduplicated);
    assert_eq!(retry.sandbox.job_id, cloned.sandbox.job_id);

    let missing = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: JobId::new(0, 999).to_string(),
                mode: RpcSnapshotMode::Fork,
            },
            &opts,
        )
        .unwrap_err();
    assert_eq!(missing.code, StatusCode::NotFound);
}

/// Issue #2021: a paused job is `Stopped` over RVRP, with its stop snapshot, on get and on list
/// and to a client that never held it; a terminal exit stays `Exited`.
#[test]
fn rvrp_get_and_list_tell_a_stopped_job_from_an_exited_one() {
    let stack = Stack::start();
    let paused = stack.create_running_idem("00000000000000000000000000000021", "{}");
    let exited = stack.create_running_idem("00000000000000000000000000000022", "{}");
    let connect = || {
        EdgeServiceClient::new(
            ClientConn::connect(
                stack.api.rpc_addr().unwrap(),
                ClientConnectConfig::default(),
            )
            .expect("connect RVRP"),
        )
    };
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let pauser = connect();
    let snap = pauser
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: paused.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &opts,
        )
        .expect("stop snapshot");
    assert_eq!(snap.manifest_digest, MANIFEST);
    stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: exited,
                reason: ExitReason::Exited,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 7,
                exited_at_unix_ms: 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    let client = connect();
    let both = |job: JobId| {
        let jid = job.to_string();
        let got = client
            .get_sandbox(
                &GetSandboxRequest {
                    job_id: jid.clone(),
                },
                &opts,
            )
            .expect("get");
        let listed = client
            .list_sandboxes(&ListSandboxesRequest { limit: 0 }, &opts)
            .expect("list")
            .sandboxes
            .into_iter()
            .find(|r| r.job_id == jid)
            .expect("listed");
        assert_eq!(got, listed);
        got
    };

    let rec = both(paused);
    assert_eq!(
        (rec.state, rec.last_snapshot),
        (SandboxState::Stopped, MANIFEST)
    );
    let (_, http) = stack.get(&format!("/v1/sandboxes/{paused}"));
    assert!(http.contains(r#""state":"stopped""#), "{http}");
    assert!(http.contains(&manifest_snap_id()), "{http}");

    let rec = both(exited);
    assert_eq!(
        (rec.state, rec.exit_code, rec.last_snapshot),
        (SandboxState::Exited, 7, [0; 32])
    );

    client
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: [0xe4; 16],
                manifest_digest: MANIFEST,
                mode: RestoreMode::Resume,
                job_id: paused.to_string(),
                tier: RpcTier::OnDemand,
                preemption: RpcPreemption::Move,
                wait: false,
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            },
            &opts,
        )
        .expect("resume");
    let rec = both(paused);
    assert_eq!(
        (rec.state, rec.exit_count, rec.last_snapshot),
        (SandboxState::Pending, 0, [0; 32])
    );
}

/// Issue #2136: a resume starts a new incarnation, and the snapshot it started from is not a
/// snapshot of that one. The first answer, a retry of the same request and a read agree.
#[test]
fn a_resumed_sandbox_shows_no_last_snapshot_in_the_answer_its_retry_or_a_read() {
    let stack = Stack::start();
    let job = stack.create_running_idem("00000000000000000000000000000031", "{}");
    let path = format!("/v1/sandboxes/{job}");
    let (status, body) = stack.post(&format!("{path}/snapshot"), r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    let (_, stopped) = stack.get(&path);
    let field = format!(r#""last_snapshot_id":"{}""#, manifest_snap_id());
    assert!(stopped.contains(&field), "{stopped}");

    let rpath = resume_path(job);
    let rkey = "00000000000000000000000000000032";
    let (status, first) = stack.post_idem(&rpath, rkey, "{}");
    assert_eq!(status, 201, "{first}");
    let (status, retry) = stack.post_idem(&rpath, rkey, "{}");
    assert_eq!(status, 200, "{retry}");
    let (status, read) = stack.get(&path);
    assert_eq!(status, 200, "{read}");
    for answer in [&first, &retry, &read] {
        assert!(!answer.contains("last_snapshot"), "{answer}");
    }

    // The log still holds the digest, as the snapshot of the incarnation before.
    let q = stack.log.query_job(job);
    assert_eq!(q.last_snapshot, Some(MANIFEST));
    assert_ne!(q.last_snapshot_incarnation, q.incarnation);
    assert_eq!(q.current_snapshot(), None);
}

#[test]
fn a_live_snapshot_is_recorded_under_the_incarnation_not_the_placement_epoch() {
    let stack = Stack::start();
    let (status, body) = stack.post_idem("/v1/sandboxes", "00000000000000000000000000000071", "{}");
    assert_eq!(status, 201, "{body}");
    let job = job_id_of(&body);
    stack.run(job, 7);
    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{job}/snapshot"),
        r#"{"mode":"fork"}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");
    let query = stack.log.query_job(job);
    assert_eq!(query.incarnation, 1);
    assert_eq!(query.current_snapshot(), Some(MANIFEST));
}

#[test]
fn stop_owner_delayed_across_a_resume_keeps_the_capture_incarnation() {
    let stack = Stack::start_with(true);
    let (status, body) = stack.post_as_idem(
        KEY_A,
        "/v1/sandboxes",
        "00000000000000000000000000000041",
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    let job = job_id_of(&body);
    stack.run(job, 1);
    let proxy = InterceptingLogServer::start(stack.log.clone());
    let stop_front = start_api(proxy.addr, true);
    let resume_front = stack.api.local_addr();
    let snapshots = Arc::clone(&stack.worker.snapshots);
    let resumed = AtomicBool::new(false);
    let rpath = resume_path(job);
    let rpath_hook = rpath.clone();
    let rkey = "00000000000000000000000000000042";
    let (owner_tx, owner_rx) = std::sync::mpsc::channel();
    let moved = ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job,
        worker_id: WORKER,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        reason: ExitReason::Moved,
        exit_code: 0,
        exited_at_unix_ms: 2,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    proxy.set_hook(Some(Box::new(move |log, msg| {
        // Hold the stop front's first log call after the worker has answered.
        if !snapshots.lock().unwrap().is_empty() && !resumed.swap(true, Ordering::AcqRel) {
            let blob = BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                MANIFEST,
            );
            assert!(matches!(
                log.append_exit_with_result(TERM, moved, Some(blob))
                    .unwrap(),
                ExitOutcome::Recorded { .. }
            ));
            let (status, first) = http_idem(
                resume_front,
                Some(KEY_A),
                "POST",
                &rpath_hook,
                Some(rkey),
                "{}",
            );
            assert_eq!(status, 201, "{first}");
            assert!(!first.contains("last_snapshot"), "{first}");
        }
        if let ControlMessage::RecordManifestOwner {
            capture_incarnation,
            ..
        } = msg
        {
            owner_tx.send(*capture_incarnation).unwrap();
        }
        InterceptAction::Pass
    })));
    let path = format!("/v1/sandboxes/{job}");
    let stop = format!("{path}/snapshot");
    let (status, body) = http_as(
        stop_front.local_addr(),
        Some(KEY_A),
        "POST",
        &stop,
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 503, "{body}");
    assert!(body.contains("stop_unconfirmed"), "{body}");
    assert_eq!(owner_rx.try_recv().unwrap(), 1);
    let query = stack.log.query_job(job);
    assert_eq!((query.state, query.incarnation), (JobState::Pending, 2));
    assert_eq!(
        (query.last_snapshot, query.last_snapshot_incarnation),
        (Some(MANIFEST), 1)
    );

    let (status, read) = http_as(resume_front, Some(KEY_A), "GET", &path, "");
    assert_eq!(status, 200, "{read}");
    let (status, retry) = stack.post_as_idem(KEY_A, &rpath, rkey, "{}");
    assert_eq!(status, 200, "{retry}");
    for answer in [&read, &retry] {
        assert!(!answer.contains("last_snapshot"), "{answer}");
    }
    let no_digest_key = "00000000000000000000000000000043";
    for (path, idem, body) in [
        (rpath.as_str(), Some(no_digest_key), "{}"),
        (&stop, None, r#"{"mode":"stop"}"#),
    ] {
        let (status, answer) = http_idem(
            stack.api.local_addr(),
            Some(KEY_A),
            "POST",
            path,
            idem,
            body,
        );
        assert_eq!(status, 409, "{answer}");
        assert!(!answer.contains(&manifest_hex()), "{answer}");
    }
    for (key, request, expected) in [(KEY_A, 0x44, 201), (KEY_B, 0x45, 404)] {
        let idem = idem_of(request);
        let (status, body) = http_idem(
            stop_front.local_addr(),
            Some(key),
            "POST",
            &clone_path(&MANIFEST),
            Some(&idem),
            "{}",
        );
        assert_eq!(status, expected, "{body}");
    }

    // Now the no-digest resume must resolve its default, even though the old digest is owned.
    stack.run(job, 2);
    stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                epoch: PlacementEpoch(2),
                ..moved
            },
        )
        .unwrap();
    let (status, body) = stack.post_as_idem(KEY_A, &rpath, no_digest_key, "{}");
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("no current snapshot"), "{body}");
}

#[test]
fn http_restore_from_another_tenants_manifest_is_404_like_an_unknown_one() {
    let stack = Stack::start_with(true);
    let (m_a, m_b, unknown) = ([0xa1; 32], [0xb2; 32], [0xee; 32]);
    let job_a = stack.snapshot_as(KEY_A, 0x01, "fork", m_a);
    let job_b = stack.snapshot_as(KEY_B, 0x02, "stop", m_b);
    let snap_a = snap_id_of(&m_a);
    let snap_unknown = snap_id_of(&unknown);
    let jobs_before = stack.log.list_jobs().len();

    // B cannot snapshot A's sandbox, and gets no manifest out of trying.
    let (status, body) = stack.post_as(KEY_B, &format!("/v1/sandboxes/{}/snapshot", job_a), "");
    assert_eq!(status, 404, "{body}");
    assert!(!body.contains(&hex(&m_a)), "{body}");
    assert!(!body.contains(&snap_a), "{body}");

    // B naming A's snapshot gets exactly what B naming an unknown snapshot gets, on both
    // clone and resume of B's own stopped job.
    {
        let foreign = stack.post_as_idem(KEY_B, &clone_path(&m_a), &idem_of(0x10), "{}");
        let missing = stack.post_as_idem(KEY_B, &clone_path(&unknown), &idem_of(0x11), "{}");
        assert_eq!(foreign.0, 404, "clone: {}", foreign.1);
        assert!(
            foreign.1.contains(r#""error":"snapshot_not_found""#),
            "{}",
            foreign.1
        );
        assert_eq!(
            foreign.1.replace(&snap_a, "<snap>"),
            missing.1.replace(&snap_unknown, "<snap>"),
            "clone: a foreign snapshot must read like an unknown one"
        );
    }
    {
        let foreign = stack.post_as_idem(
            KEY_B,
            &resume_path(job_b),
            &idem_of(0x12),
            &format!(r#"{{"snapshot_id":"{snap_a}"}}"#),
        );
        let missing = stack.post_as_idem(
            KEY_B,
            &resume_path(job_b),
            &idem_of(0x13),
            &format!(r#"{{"snapshot_id":"{snap_unknown}"}}"#),
        );
        assert_eq!(foreign.0, 404, "resume: {}", foreign.1);
        assert!(
            foreign.1.contains(r#""error":"snapshot_not_found""#),
            "{}",
            foreign.1
        );
        assert_eq!(
            foreign.1.replace(&snap_a, "<snap>"),
            missing.1.replace(&snap_unknown, "<snap>"),
            "resume: a foreign snapshot must read like an unknown one"
        );
    }
    assert_eq!(stack.log.list_jobs().len(), jobs_before);
    let q = stack.log.query_job(job_b);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(q.create_request.unwrap().manifest_digest, [0u8; 32]);

    // A resume of a stopped sandbox with no `last_snapshot` has to name a snapshot; `job_b`
    // has `last_snapshot == Some(m_b)` (tested below and in `phase2_endpoints.rs`).
    let (status, body) = stack.post_as_idem(
        KEY_B,
        "/v1/sandboxes",
        "00000000000000000000000000000099",
        "{}",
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    let (status, body) = stack.post_as(KEY_B, &resume_path(no_snap_job), "{}");
    assert_eq!(status, 400, "{body}");

    // The admin key does not lift the rule: the job's own tenant must own the snapshot.
    for (body_str, expected) in [
        (format!(r#"{{"tenant_id":{TENANT_B}}}"#), 404),
        ("{}".to_owned(), 404),
        (format!(r#"{{"tenant_id":{TENANT_A}}}"#), 201),
    ] {
        let (status, body) = stack.post_as_idem(
            ADMIN_KEY,
            &clone_path(&m_a),
            &idem_of(0x20 + expected as u8),
            &body_str,
        );
        assert_eq!(status, expected, "admin clone {body_str}: {body}");
    }
    let (status, body) = stack.post_as_idem(
        ADMIN_KEY,
        &resume_path(job_b),
        &idem_of(0x30),
        &format!(r#"{{"snapshot_id":"{snap_a}"}}"#),
    );
    assert_eq!(
        status, 404,
        "admin resume of B's job from A's snapshot: {body}"
    );

    // Owners restore from their own snapshots, through any API front on the same log: the
    // record is in the log, so a front started later (a restart, another replica) agrees.
    let replica = start_api(stack.log_server.local_addr(), true);
    // Warm replica's opaque snapshot ID map by reading A's job view.
    let (get_st, get_body) = http_as(
        replica.local_addr(),
        Some(KEY_A),
        "GET",
        &format!("/v1/sandboxes/{job_a}"),
        "",
    );
    assert_eq!(get_st, 200, "{get_body}");
    for (rid, addr) in [(0x50, stack.api.local_addr()), (0x51, replica.local_addr())] {
        let idem = idem_of(rid);
        let (status, body) = http_idem(
            addr,
            Some(KEY_A),
            "POST",
            &clone_path(&m_a),
            Some(&idem),
            "{}",
        );
        assert!(status == 201 || status == 200, "{body}");
        let cloned = stack
            .log
            .query_job(job_id_of(&body))
            .create_request
            .unwrap();
        assert_eq!((cloned.tenant_id, cloned.manifest_digest), (TENANT_A, m_a));
        let (status, body) = http_idem(
            addr,
            Some(KEY_B),
            "POST",
            &clone_path(&m_a),
            Some(&idem),
            "{}",
        );
        assert_eq!(status, 404, "{body}");
    }
    let (status, body) = http_idem(
        replica.local_addr(),
        Some(KEY_B),
        "POST",
        &resume_path(job_b),
        Some(&idem_of(0x40)),
        "{}",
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
        let (status, resp) = stack.post_as_idem(key, "/v1/sandboxes", &idem_of(request_id), "{}");
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        stack.run(job, 1);
        stack.worker.set_manifest(manifest);
        let snap = client
            .snapshot_sandbox(
                &SnapshotSandboxRequest {
                    job_id: job.to_string(),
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
                job_id: job_a.to_string(),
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
        job_id: if job.is_zero() {
            String::new()
        } else {
            job.to_string()
        },
        tier: RpcTier::OnDemand,
        preemption: RpcPreemption::Move,
        wait: false,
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
        .query_job(cloned.sandbox.job_id.parse().unwrap())
        .create_request
        .unwrap();
    assert_eq!((cloned.tenant_id, cloned.manifest_digest), (TENANT_A, m_a));
    let resumed = client
        .restore_sandbox(
            &restore(RestoreMode::Resume, m_b, 0x14, job_b),
            &opts(KEY_B),
        )
        .expect("owner resumes");
    assert_eq!(resumed.sandbox.job_id, job_b.to_string());
}

#[test]
fn stop_the_log_does_not_record_is_an_error_that_names_the_manifest() {
    let stack = Stack::start();
    let job = stack.create_running_idem("00000000000000000000000000000006", "{}");
    // A move is open: the log takes `Moved` as the source half of the move, not as a stop.
    stack
        .log
        .append_placement(
            TERM,
            PlacementRecord {
                kind: PlacementKind::MoveIntent,
                ..PlacementRecord::assigned(
                    job,
                    WORKER + 1,
                    Attempt(1),
                    PlacementEpoch(2),
                    0,
                    0,
                    1_000,
                )
            },
        )
        .expect("open move intent");

    let (status, body) = stack.post(
        &format!("/v1/sandboxes/{}/snapshot", job),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("stop_not_recorded"), "{body}");
    assert!(body.contains(&snap_id_of(&MANIFEST)), "{body}");
    assert_ne!(stack.log.query_job(job).state, JobState::Exited);
}

#[test]
fn terminate_that_meets_a_racing_stop_cancels_it() {
    for worker_answer in [TerminateStatus::AlreadyExited, TerminateStatus::NotFound] {
        let stack = Stack::start();
        let job = stack.create_running_idem("00000000000000000000000000000007", "{}");
        let path = format!("/v1/sandboxes/{}", job);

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
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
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
            r#"{{"runtime":"bare","spec_digest":"{}","ram_mib":256}}"#,
            hex(&[0x5c; 32])
        ),
    );
    assert_eq!(status, 201, "{body}");
    let job = job_id_of(&body);
    let jobs_before = stack.log.list_jobs().len();

    let (status, body) = stack.post_as_idem(ADMIN_KEY, &resume_path(job), &idem_of(0x50), "{}");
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
                job_id: job.to_string(),
                tier: RpcTier::OnDemand,
                preemption: RpcPreemption::Move,
                wait: false,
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

/// Termination is final for a job's id: a sandbox that ended for good is not started again
/// under it on either protocol, with a manifest of its own or without one, and its record
/// stays as it was. Its snapshots start new jobs.
#[test]
fn a_terminal_job_is_not_resumed_on_either_protocol() {
    let stack = Stack::start();
    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));

    for (n, (reason, text)) in [
        (ExitReason::Killed, "killed"),
        (ExitReason::Exited, "exited"),
        (ExitReason::Signaled, "signaled"),
        (ExitReason::Failed, "failed"),
    ]
    .into_iter()
    .enumerate()
    {
        let n = n as u8;
        let job = stack.create_running_idem(&idem_of(0x60 + n), "{}");
        stack.log.record_manifest_owner(job, MANIFEST, 1).unwrap();
        stack
            .log
            .append_exit(
                TERM,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: job,
                    worker_id: WORKER,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    exit_code: 0,
                    reason,
                    exited_at_unix_ms: 2_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .unwrap();
        let jobs_before = stack.log.list_jobs().len();

        // Populate the API's opaque snapshot ID map via GET before testing explicit snapshot_id resume.
        let (status, view) = stack.get(&format!("/v1/sandboxes/{job}"));
        assert_eq!(status, 200, "{view}");
        assert!(view.contains(&format!(r#""reason":"{text}""#)), "{view}");

        let rpath = resume_path(job);
        let with_snap = format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id());
        for (idem, body) in [
            (idem_of(0x70 + n), "{}".to_owned()),
            (idem_of(0x80 + n), with_snap),
        ] {
            let (status, resp) = stack.post_idem(&rpath, &idem, &body);
            assert_eq!(status, 409, "{text}: {resp}");
            assert!(
                resp.contains(r#""error":"resume_conflict""#),
                "{text}: {resp}"
            );
        }

        let err = client
            .restore_sandbox(
                &RestoreSandboxRequest {
                    request_id: [0x90 + n; 16],
                    manifest_digest: MANIFEST,
                    mode: RestoreMode::Resume,
                    job_id: job.to_string(),
                    tier: RpcTier::OnDemand,
                    preemption: RpcPreemption::Move,
                    wait: false,
                    cpu_millis: 0,
                    memory_mib: 0,
                    name: String::new(),
                },
                &opts,
            )
            .unwrap_err();
        assert_eq!(err.code, StatusCode::FailedPrecondition, "{text}: {err:?}");

        let after = stack.log.query_job(job);
        assert_eq!(after.state, JobState::Exited, "{text}");
        assert_eq!(after.incarnation, 1, "{text}");
        assert_eq!(after.exit.map(|e| e.reason), Some(reason));
        assert_eq!(stack.log.list_jobs().len(), jobs_before, "{text}");

        // The same snapshot still starts a new sandbox under a new id.
        let (status, resp) = stack.post_idem(&clone_path(&MANIFEST), &idem_of(0xa0 + n), "{}");
        assert_eq!(status, 201, "{text}: {resp}");
        assert_ne!(job_id_of(&resp), job);
    }
}

enum InterceptAction {
    Pass,
    Reply(Box<ControlMessage>),
    DropConn,
}

type OnLogMsg = Box<dyn Fn(&SharedShardLog, &ControlMessage) -> InterceptAction + Send + Sync>;

/// In-process `"RVSC"` log server backed by [`SharedShardLog`] with a per-message hook
/// to inject backend drops, lost acknowledgements, and log errors.
struct InterceptingLogServer {
    addr: SocketAddr,
    on_msg: Arc<Mutex<Option<OnLogMsg>>>,
    stop: Arc<AtomicBool>,
    accept_handle: Option<thread::JoinHandle<()>>,
    client_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>>,
}

impl InterceptingLogServer {
    fn start(log: SharedShardLog) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind intercepting log");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let on_msg: Arc<Mutex<Option<OnLogMsg>>> = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let client_handles: Arc<Mutex<Vec<thread::JoinHandle<()>>>> =
            Arc::new(Mutex::new(Vec::new()));

        let (on_msg_c, stop_c, clients_c) = (
            Arc::clone(&on_msg),
            Arc::clone(&stop),
            Arc::clone(&client_handles),
        );
        let accept_handle = thread::spawn(move || {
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
                let log_h = log.clone();
                let on_msg_h = Arc::clone(&on_msg_c);
                let stop_h = Arc::clone(&stop_c);
                let h = thread::spawn(move || {
                    let mut peek_buf = [0u8; 1];
                    while !stop_h.load(Ordering::Acquire) {
                        let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
                        match stream.peek(&mut peek_buf) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let Ok((hdr, msg)) = read_control_frame(&mut stream) else {
                            break;
                        };
                        let action = on_msg_h
                            .lock()
                            .unwrap()
                            .as_ref()
                            .map_or(InterceptAction::Pass, |f| f(&log_h, &msg));
                        let reply = match action {
                            InterceptAction::Pass => match log_h.handle_control_message(msg) {
                                Ok(r) => r,
                                Err(_) => break,
                            },
                            InterceptAction::Reply(r) => *r,
                            InterceptAction::DropConn => break,
                        };
                        if write_control_frame(&mut stream, hdr.correlation_id, &reply).is_err() {
                            break;
                        }
                    }
                });
                clients_c.lock().unwrap().push(h);
            }
        });

        Self {
            addr,
            on_msg,
            stop,
            accept_handle: Some(accept_handle),
            client_handles,
        }
    }

    fn on_query_after_append(&self, hook: OnLogMsg) {
        let appended = AtomicBool::new(false);
        self.set_hook(Some(Box::new(move |log, msg| {
            match msg {
                ControlMessage::AppendCreate { .. } => appended.store(true, Ordering::Relaxed),
                ControlMessage::QueryJob { .. } if appended.load(Ordering::Relaxed) => {
                    return hook(log, msg);
                }
                _ => {}
            }
            InterceptAction::Pass
        })));
    }

    fn set_hook(&self, hook: Option<OnLogMsg>) {
        *self.on_msg.lock().unwrap() = hook;
    }

    fn on_query_after_wait(
        &self,
        during_wait: impl Fn(&SharedShardLog, JobId) + Send + Sync + 'static,
        query: OnLogMsg,
    ) {
        let waited = AtomicBool::new(false);
        self.set_hook(Some(Box::new(move |log, msg| {
            match msg {
                ControlMessage::WaitReady { job_id, .. } => {
                    during_wait(log, *job_id);
                    waited.store(true, Ordering::Relaxed);
                }
                ControlMessage::QueryJob { .. } if waited.load(Ordering::Relaxed) => {
                    return query(log, msg);
                }
                _ => {}
            }
            InterceptAction::Pass
        })));
    }
}

impl Drop for InterceptingLogServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        let handles: Vec<_> = self.client_handles.lock().unwrap().drain(..).collect();
        for h in handles {
            let _ = h.join();
        }
    }
}

fn run_job(log: &SharedShardLog, job_id: JobId, epoch: u64) {
    log.append_placement(
        TERM,
        PlacementRecord::assigned(
            job_id,
            WORKER,
            Attempt(1),
            PlacementEpoch(epoch),
            0,
            0,
            1_000,
        ),
    )
    .expect("placement");
    log.report_ready(ReadyReport {
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(epoch),
        ready: true,
        control_endpoint: "unix:///run/rvisor/w.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
}

fn restore_front(
    stack: &Stack,
    tenants: bool,
) -> (InterceptingLogServer, ApiServer, EdgeServiceClient) {
    let log_server = InterceptingLogServer::start(stack.log.clone());
    let api = start_api(log_server.addr, tenants);
    let conn =
        ClientConn::connect(api.rpc_addr().unwrap(), ClientConnectConfig::default()).unwrap();
    (log_server, api, EdgeServiceClient::new(conn))
}

fn clone_request() -> RestoreSandboxRequest {
    RestoreSandboxRequest {
        request_id: [0x31; 16],
        manifest_digest: MANIFEST,
        mode: RestoreMode::Clone,
        job_id: String::new(),
        tier: RpcTier::Spot,
        preemption: RpcPreemption::Terminate,
        wait: false,
        cpu_millis: 750,
        memory_mib: 256,
        name: "Clone".into(),
    }
}

#[test]
fn rvrp_accepted_restore_survives_a_dropped_status_read() {
    let stack = Stack::start();
    let (server, _api, client) = restore_front(&stack, false);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let created = client
        .create_sandbox(
            &CreateSandboxRequest {
                request_id: [0x30; 16],
                spec_digest: [0; 32],
                image_digest: [0; 32],
                tier: RpcTier::Spot,
                preemption: RpcPreemption::Stop,
                wait: false,
                cpu_millis: 1500,
                memory_mib: 300,
                name: "Anchor".into(),
            },
            &opts,
        )
        .unwrap();
    let source: JobId = created.job_id.parse().unwrap();
    stack.run(source, 1);
    client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: source.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &opts,
        )
        .unwrap();
    let restore = |req: &RestoreSandboxRequest| {
        server.on_query_after_append(Box::new(|_, _| InterceptAction::DropConn));
        let reply = client.restore_sandbox(req, &opts);
        server.set_hook(None);
        reply
    };

    let clone = RestoreSandboxRequest {
        request_id: [0; 16],
        ..clone_request()
    };
    let resume = RestoreSandboxRequest {
        mode: RestoreMode::Resume,
        job_id: source.to_string(),
        manifest_digest: [0; 32],
        tier: RpcTier::OnDemand,
        preemption: RpcPreemption::Move,
        name: String::new(),
        ..clone_request()
    };
    for req in [&clone, &resume] {
        let reply = restore(req).unwrap();
        assert!(!reply.deduplicated);
        let record = reply.sandbox;
        let job: JobId = record.job_id.parse().unwrap();
        let incarnation = stack.log.query_job(job).incarnation;
        assert_eq!(stack.log.list_jobs().len(), 2);
        if req.mode == RestoreMode::Clone {
            assert_eq!(record.name, "clone");
            assert_ne!(job, source);
            assert_eq!(incarnation, 1);
            assert_eq!(record.preemption, RpcPreemption::Terminate);
            assert_eq!((record.cpu_millis, record.memory_mib), (750, 256));
        } else {
            assert_eq!(record.name, "anchor");
            assert_eq!(job, source);
            assert_eq!(incarnation, 2);
            assert_eq!(record.preemption, RpcPreemption::Stop);
            assert_eq!((record.cpu_millis, record.memory_mib), (1500, 300));
        }
        assert_eq!(record.tier, RpcTier::Spot);
        assert_eq!(record.state, SandboxState::Pending);
        let get = GetSandboxRequest {
            job_id: job.to_string(),
        };
        assert_eq!(record, client.get_sandbox(&get, &opts).unwrap());
    }
    assert_eq!(restore(&resume).unwrap_err().code, StatusCode::Unavailable);
    assert_eq!(stack.log.query_job(source).incarnation, 2);
    assert_eq!(stack.log.list_jobs().len(), 2);

    server.on_query_after_wait(
        |log, job| run_job(log, job, 1),
        Box::new(|_, _| InterceptAction::DropConn),
    );
    let waited = RestoreSandboxRequest {
        request_id: [0x32; 16],
        wait: true,
        ..clone_request()
    };
    let ready = client.restore_sandbox(&waited, &opts).unwrap().sandbox;
    server.set_hook(None);
    assert_eq!(ready.state, SandboxState::Running);
    assert_eq!(ready.worker_id, WORKER);
    assert_eq!(stack.log.list_jobs().len(), 3);

    server.on_query_after_wait(
        |log, job_id| {
            run_job(log, job_id, 9);
            log.append_exit(
                TERM,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id,
                    reason: ExitReason::Killed,
                    worker_id: WORKER,
                    epoch: PlacementEpoch(9),
                    attempt: Attempt(1),
                    exit_code: 137,
                    exited_at_unix_ms: 2_000,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
            )
            .unwrap();
        },
        Box::new(|_, _| InterceptAction::DropConn),
    );
    let killed = client
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: [0x33; 16],
                ..waited
            },
            &opts,
        )
        .unwrap()
        .sandbox;
    server.set_hook(None);
    assert_eq!(killed.state, SandboxState::Exited);
    assert_eq!(killed.exit_reason, SandboxExitReason::Killed);
    assert_eq!((killed.exit_code, killed.exit_count), (137, 1));
    assert_eq!(
        (killed.worker_id, killed.attempt, killed.epoch),
        (WORKER, 1, 9)
    );
    let get = GetSandboxRequest {
        job_id: killed.job_id.clone(),
    };
    assert_eq!(killed, client.get_sandbox(&get, &opts).unwrap());
}

#[test]
fn rvrp_tenant_restore_checks_the_owner_and_reads_again_after_waiting() {
    let stack = Stack::start_with(true);
    stack.snapshot_as(KEY_A, 1, "fork", MANIFEST);
    let (server, _api, client) = restore_front(&stack, true);
    let opts = CallOptions::with_auth(KEY_A).with_deadline(Duration::from_secs(5));
    let mut req = clone_request();
    let foreign_owner = |log: &SharedShardLog, msg: &ControlMessage| {
        let mut reply = log.handle_control_message(msg.clone()).unwrap();
        if let ControlMessage::QueryJobReply {
            create_request: Some(create),
            ..
        } = &mut reply
        {
            create.tenant_id = TENANT_B;
        }
        InterceptAction::Reply(Box::new(reply))
    };
    server.on_query_after_append(Box::new(foreign_owner));
    assert_eq!(
        client.restore_sandbox(&req, &opts).unwrap_err().code,
        StatusCode::NotFound
    );
    assert_eq!(stack.log.list_jobs().len(), 2);

    server.on_query_after_wait(
        |log, job| run_job(log, job, 1),
        Box::new(|_, _| InterceptAction::Pass),
    );
    req.wait = true;
    let reply = client.restore_sandbox(&req, &opts).unwrap();
    assert!(reply.deduplicated);
    assert_eq!(reply.sandbox.state, SandboxState::Running);
    assert_eq!(reply.sandbox.worker_id, WORKER);

    req.request_id = [0x32; 16];
    server.on_query_after_wait(|log, job| run_job(log, job, 1), Box::new(foreign_owner));
    assert_eq!(
        client.restore_sandbox(&req, &opts).unwrap_err().code,
        StatusCode::NotFound
    );
}

#[test]
fn rvrp_digest_free_resume_racing_a_stop_is_refused_then_uses_the_stop_manifest() {
    let stack = Stack::start();
    let (server, _api, client) = restore_front(&stack, false);
    let opts = CallOptions::default().with_deadline(Duration::from_secs(5));
    let source = stack.create_running("{}");
    let index = stack.log.ping().2;
    let appends = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&appends);
    server.set_hook(Some(Box::new(move |log, msg| {
        if matches!(msg, ControlMessage::AppendCreate { .. })
            && seen.fetch_add(1, Ordering::AcqRel) == 0
        {
            let moved = ExitRecord {
                record_version: RECORD_VERSION,
                job_id: source,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            };
            let blob = BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                MANIFEST,
            );
            log.append_exit_with_result(TERM, moved, Some(blob))
                .unwrap();
        }
        InterceptAction::Pass
    })));
    let resume = RestoreSandboxRequest {
        request_id: [0x34; 16],
        mode: RestoreMode::Resume,
        job_id: source.to_string(),
        manifest_digest: [0; 32],
        name: String::new(),
        ..clone_request()
    };

    let err = client.restore_sandbox(&resume, &opts).unwrap_err();
    assert_eq!(err.code, StatusCode::FailedPrecondition, "{err:?}");
    assert_eq!(appends.load(Ordering::Acquire), 1);
    let job = stack.log.query_job(source);
    assert_eq!(job.incarnation, 1);
    assert_eq!(job.current_snapshot(), Some(MANIFEST));
    assert_eq!(job.create_request.unwrap().flags.mode(), CreateMode::Create);
    assert_eq!(stack.log.ping().2, index + 1, "only the stop was appended");

    let reply = client.restore_sandbox(&resume, &opts).unwrap();
    assert!(!reply.deduplicated);
    assert_eq!(appends.load(Ordering::Acquire), 2);
    assert_eq!(reply.sandbox.job_id, source.to_string());
    let job = stack.log.query_job(source);
    assert_eq!(job.incarnation, 2);
    let record = job.create_request.unwrap();
    assert_eq!(record.flags.mode(), CreateMode::Resume);
    assert_eq!(record.manifest_digest, MANIFEST);
}

struct InterceptingStack {
    log: SharedShardLog,
    log_server: InterceptingLogServer,
    worker: MockWorker,
    api: ApiServer,
}

impl InterceptingStack {
    fn start() -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
        let log_server = InterceptingLogServer::start(log.clone());
        let worker = MockWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: WORKER,
            identity: "worker-42".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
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
        let api = start_api(log_server.addr, false);
        Self {
            log,
            log_server,
            worker,
            api,
        }
    }

    fn create_running(&self, req_id: &str) -> JobId {
        let (status, resp) = http_idem(
            self.api.local_addr(),
            None,
            "POST",
            "/v1/sandboxes",
            Some(req_id),
            "{}",
        );
        assert_eq!(status, 201, "{resp}");
        let job = job_id_of(&resp);
        self.log
            .append_placement(
                TERM,
                PlacementRecord::assigned(job, WORKER, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
            )
            .expect("placement");
        self.log.report_ready(ReadyReport {
            job_id: job,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: "unix:///run/rvisor/w.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });
        job
    }
}

#[test]
fn stop_snapshot_backend_error_on_append_exit_is_503_retriable_and_later_stop_converges() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b1");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");

    stack.log_server.set_hook(Some(Box::new(|_, msg| {
        if matches!(msg, ControlMessage::AppendExit { .. }) {
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));

    let (status, headers, body) = http_with_headers(
        stack.api.local_addr(),
        None,
        "POST",
        &path,
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 503, "{body}");
    assert!(
        headers.to_ascii_lowercase().contains("retry-after:"),
        "missing Retry-After header: {headers}"
    );
    assert!(body.contains(r#""error":"stop_unconfirmed""#), "{body}");
    assert!(body.contains(&id), "{body}");
    assert!(body.contains(&snap_id_of(&MANIFEST)), "{body}");
    assert_eq!(stack.log.query_job(job).state, JobState::Running);

    // A repeat before the worker's exit report lands sees AlreadyExited for this placement while
    // the log still shows this placement live with this incarnation's snapshot: 503 retriable.
    stack.worker.set_status(SnapshotStatus::AlreadyExited);
    let (status, headers, body) = http_with_headers(
        stack.api.local_addr(),
        None,
        "POST",
        &path,
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 503, "{body}");
    assert!(
        headers.to_ascii_lowercase().contains("retry-after:"),
        "missing Retry-After header: {headers}"
    );
    assert!(body.contains(r#""error":"stop_unconfirmed""#), "{body}");
    assert!(body.contains(&id), "{body}");
    assert!(body.contains(&snap_id_of(&MANIFEST)), "{body}");
    assert_eq!(stack.log.query_job(job).state, JobState::Running);

    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let client = EdgeServiceClient::new(conn);
    let rpc_err = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: job.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &CallOptions::default().with_deadline(Duration::from_secs(5)),
        )
        .unwrap_err();
    assert_eq!(rpc_err.code, StatusCode::Unavailable, "{rpc_err:?}");

    // Worker answering NotFound keeps the existing refusal (not 503).
    stack.worker.set_status(SnapshotStatus::NotFound);
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"worker_job_not_found""#), "{body}");
    assert_eq!(stack.log.query_job(job).state, JobState::Running);

    // Once the worker's own Moved exit lands in the log, a later stop returns the same manifest
    // without touching the worker again.
    stack.log_server.set_hook(None);
    stack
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
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("record worker exit");

    let snaps_before = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), snaps_before);
}

#[test]
fn stop_snapshot_readback_failure_after_append_exit_error_returns_stop_unconfirmed() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b2");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");

    let saw_append_exit = Arc::new(AtomicBool::new(false));
    let saw_c = Arc::clone(&saw_append_exit);
    stack
        .log_server
        .set_hook(Some(Box::new(move |_, msg| match msg {
            ControlMessage::AppendExit { .. } => {
                saw_c.store(true, Ordering::Release);
                InterceptAction::DropConn
            }
            ControlMessage::QueryJob { .. } if saw_c.load(Ordering::Acquire) => {
                InterceptAction::DropConn
            }
            _ => InterceptAction::Pass,
        })));

    let (status, headers, body) = http_with_headers(
        stack.api.local_addr(),
        None,
        "POST",
        &path,
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 503, "{body}");
    assert!(
        headers.to_ascii_lowercase().contains("retry-after:"),
        "missing Retry-After header: {headers}"
    );
    assert!(body.contains(r#""error":"stop_unconfirmed""#), "{body}");
    assert!(body.contains(&id), "{body}");
    assert!(body.contains(&snap_id_of(&MANIFEST)), "{body}");

    saw_append_exit.store(false, Ordering::Release);
    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .expect("connect RVRP");
    let client = EdgeServiceClient::new(conn);
    let rpc_err = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: job.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &CallOptions::default().with_deadline(Duration::from_secs(5)),
        )
        .unwrap_err();
    assert_eq!(rpc_err.code, StatusCode::Unavailable, "{rpc_err:?}");
    assert!(rpc_err.message.contains(&id), "{rpc_err:?}");
    assert!(
        rpc_err.message.contains(&snap_id_of(&MANIFEST)),
        "{rpc_err:?}"
    );
}

#[test]
fn stop_snapshot_log_error_after_worker_exit_report_returns_success() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b3");
    let path = format!("/v1/sandboxes/{}/snapshot", job);

    // Worker's Moved exit report is already in the log and append_exit answers with a log error.
    stack.log_server.set_hook(Some(Box::new(|log, msg| {
        if let ControlMessage::AppendExit { record, .. } = msg {
            let _ = log.append_exit(TERM, *record);
            InterceptAction::Reply(Box::new(ControlMessage::AppendExitReply {
                outcome: None,
                error: Some("stale exit: worker exit report recorded first".into()),
            }))
        } else {
            InterceptAction::Pass
        }
    })));

    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");

    // Same race when the log answers Deduplicated for the worker's Moved exit.
    let job2 = stack.create_running("000000000000000000000000000000b4");
    let path2 = format!("/v1/sandboxes/{}/snapshot", job2);
    stack.log_server.set_hook(Some(Box::new(|log, msg| {
        if let ControlMessage::AppendExit { record, .. } = msg {
            let _ = log.append_exit(TERM, *record);
        }
        InterceptAction::Pass
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path2, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");

    // The sandbox's own terminal exit won: not a stop, and a retry cannot change that.
    let job3 = stack.create_running("000000000000000000000000000000b5");
    let path3 = format!("/v1/sandboxes/{}/snapshot", job3);
    stack.log_server.set_hook(Some(Box::new(|log, msg| {
        if let ControlMessage::AppendExit { record, .. } = msg {
            let _ = log.append_exit(
                TERM,
                ExitRecord {
                    reason: ExitReason::Killed,
                    ..*record
                },
            );
        }
        InterceptAction::Pass
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path3, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"stop_not_recorded""#), "{body}");
}

#[test]
fn stop_snapshot_lost_acknowledgement_on_append_exit_returns_success() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b6");
    let path = format!("/v1/sandboxes/{}/snapshot", job);

    // Apply the AppendExit to the log, then drop the connection so the API sees a backend error.
    stack.log_server.set_hook(Some(Box::new(|log, msg| {
        if matches!(msg, ControlMessage::AppendExit { .. }) {
            let _ = log.handle_control_message(msg.clone());
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));

    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");
    let q = stack.log.query_job(job);
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(q.last_snapshot, Some(MANIFEST));
}

#[test]
fn stop_snapshot_incarnation_2_without_manifest_does_not_return_incarnation_1_manifest() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b7");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");

    // Incarnation 1 stops and records MANIFEST.
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");

    // Resume into incarnation 2 and place at epoch 2.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000b8"),
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(status, 201, "{body}");
    stack
        .log
        .append_placement(
            TERM,
            PlacementRecord::assigned(job, WORKER, Attempt(1), PlacementEpoch(2), 0, 0, 1_000),
        )
        .expect("placement epoch 2");
    stack.log.report_ready(ReadyReport {
        job_id: job,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        ready: true,
        control_endpoint: "unix:///run/rvisor/w.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });

    // Incarnation 2 stop: worker commits m2, but recording manifest ownership fails.
    let m2 = [0xcd; 32];
    stack.worker.set_manifest(m2);
    stack.log_server.set_hook(Some(Box::new(|_, msg| {
        if matches!(msg, ControlMessage::RecordManifestOwner { .. }) {
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 503, "{body}");

    // Worker's own Moved exit for incarnation 2 lands in the log.
    stack.log_server.set_hook(None);
    stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(2),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("record incarnation 2 Moved exit");

    // A later stop must answer 409 stop_not_recorded (naming the sandbox), NOT incarnation 1's manifest.
    let snaps_before = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"stop_not_recorded""#), "{body}");
    assert!(body.contains(&id), "{body}");
    assert!(!body.contains(&manifest_hex()), "{body}");
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), snaps_before);

    // A resume that names no snapshot does not fall back to incarnation 1's; naming it works.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000bd"),
        "{}",
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("no current snapshot"), "{body}");
    assert_eq!(stack.log.query_job(job).incarnation, 2);
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000be"),
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(stack.log.query_job(job).incarnation, 3);
}

#[test]
fn stop_snapshot_whose_exit_lands_before_the_recheck_answers_like_a_stopped_job() {
    let stack = InterceptingStack::start();
    let worker_exit = |job: JobId| ExitRecord {
        record_version: RECORD_VERSION,
        job_id: job,
        reason: ExitReason::Moved,
        worker_id: WORKER,
        epoch: PlacementEpoch(1),
        attempt: Attempt(1),
        exit_code: 0,
        exited_at_unix_ms: 1,
        cpu_usec_total: 0,
        mem_byte_ms_total: 0,
    };
    // Lands the worker's own exit once the worker has answered the stop, before the API reads
    // the job again.
    let land_exit_after_worker = |job: JobId| {
        let seen = stack.worker.snapshots.lock().unwrap().len();
        let snapshots = Arc::clone(&stack.worker.snapshots);
        let landed = Arc::new(AtomicBool::new(false));
        let landed_c = Arc::clone(&landed);
        stack.log_server.set_hook(Some(Box::new(move |log, msg| {
            if matches!(msg, ControlMessage::QueryJob { .. })
                && snapshots.lock().unwrap().len() > seen
                && !landed_c.swap(true, Ordering::AcqRel)
            {
                log.append_exit(TERM, worker_exit(job))
                    .expect("record worker exit");
            }
            InterceptAction::Pass
        })));
        landed
    };

    // The first attempt records the manifest and loses the exit append.
    let job = stack.create_running("000000000000000000000000000000bb");
    let path = format!("/v1/sandboxes/{}/snapshot", job);
    stack.log_server.set_hook(Some(Box::new(|_, msg| {
        if matches!(msg, ControlMessage::AppendExit { .. }) {
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 503, "{body}");

    // The retry reads the job as running; the stop is in the log by the time it reads again.
    stack.worker.set_status(SnapshotStatus::AlreadyExited);
    let landed = land_exit_after_worker(job);
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&manifest_snap_id()), "{body}");
    assert!(landed.load(Ordering::Acquire));

    // The same race for a job whose stop recorded no manifest names that, not `not_running`.
    let job = stack.create_running("000000000000000000000000000000bc");
    let path = format!("/v1/sandboxes/{}/snapshot", job);
    let landed = land_exit_after_worker(job);
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"stop_not_recorded""#), "{body}");
    assert!(landed.load(Ordering::Acquire));
}

#[test]
fn stop_snapshot_repeat_after_resume_is_refused_not_503() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000b9");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");

    // Incarnation 1 stops and records MANIFEST.
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");

    // Resume into incarnation 2: while pending, a repeated stop is refused (409), not 503.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000ba"),
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(status, 201, "{body}");
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"not_running""#), "{body}");

    // Place incarnation 2 at a newer placement (epoch 2); no incarnation-2 snapshot exists yet.
    // Worker answering AlreadyExited must keep the existing 409 refusal, not 503.
    stack
        .log
        .append_placement(
            TERM,
            PlacementRecord::assigned(job, WORKER, Attempt(1), PlacementEpoch(2), 0, 0, 1_000),
        )
        .expect("placement epoch 2");
    stack.log.report_ready(ReadyReport {
        job_id: job,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        ready: true,
        control_endpoint: "unix:///run/rvisor/w.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });
    stack.worker.set_status(SnapshotStatus::AlreadyExited);
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"not_running""#), "{body}");

    // Even when incarnation 2 has its own snapshot, if the job moved to a newer placement before
    // the post-AlreadyExited log check, the old placement's AlreadyExited is refused (not 503).
    stack
        .log
        .record_manifest_owner(job, [0xef; 32], 2)
        .expect("record incarnation 2 snapshot");
    let moved = Arc::new(AtomicBool::new(false));
    let moved_c = Arc::clone(&moved);
    let queries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let queries_c = Arc::clone(&queries);
    stack.log_server.set_hook(Some(Box::new(move |log, msg| {
        if matches!(msg, ControlMessage::QueryJob { .. }) {
            let n = queries_c.fetch_add(1, Ordering::AcqRel);
            if n == 1 && !moved_c.swap(true, Ordering::AcqRel) {
                log.append_placement(
                    TERM,
                    PlacementRecord::assigned(
                        job,
                        WORKER,
                        Attempt(2),
                        PlacementEpoch(3),
                        0,
                        0,
                        1_000,
                    ),
                )
                .expect("advance placement to epoch 3");
            }
        }
        InterceptAction::Pass
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 409, "{body}");
    assert!(body.contains(r#""error":"not_running""#), "{body}");
}

#[test]
fn stop_snapshot_lost_api_answer_after_live_snapshot_recovers_stop_manifest_from_exit_report() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000c1");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");
    let m1 = [0x11; 32];
    let m2 = [0x22; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    // 1. Live snapshot records M1 as this incarnation's last_snapshot.
    stack.worker.set_manifest(m1);
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"fork"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&snap_id_of(&m1)), "{body}");

    // 2. Stop commits M2 at the worker, then the API's path is cut before recording owner/exit.
    stack.worker.set_manifest(m2);
    stack.log_server.set_hook(Some(Box::new(|_, msg| {
        if matches!(msg, ControlMessage::RecordManifestOwner { .. }) {
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 503, "{body}");

    // 3. Worker's Moved exit report carrying M2 lands in the log.
    stack.log_server.set_hook(None);
    stack
        .log
        .append_exit_with_result(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(m2_blob),
        )
        .expect("record worker Moved exit with stop manifest");

    // 4. Retrying stop answers M2 (not M1) from the log without calling the worker again.
    let snaps_before = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&snap_id_of(&m2)),
        "expected stop retry to return M2 ({}), got: {body}",
        snap_id_of(&m2)
    );
    assert!(
        !body.contains(&snap_id_of(&m1)),
        "stop retry returned stale M1: {body}"
    );
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), snaps_before);

    // 5. Default resume (no snapshot_id) resumes from M2.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000c2"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        stack
            .log
            .query_job(job)
            .create_request
            .expect("create request")
            .manifest_digest,
        m2
    );
}

#[test]
fn stop_snapshot_lost_api_answer_with_no_earlier_snapshot_recovers_stop_manifest_from_exit_report()
{
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000c3");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");
    let m2 = [0x33; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    // Stop commits M2 at the worker, then the API's path is cut before recording owner/exit.
    stack.worker.set_manifest(m2);
    stack.log_server.set_hook(Some(Box::new(|_, msg| {
        if matches!(msg, ControlMessage::RecordManifestOwner { .. }) {
            InterceptAction::DropConn
        } else {
            InterceptAction::Pass
        }
    })));
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 503, "{body}");

    // Worker's Moved exit report carrying M2 lands in the log.
    stack.log_server.set_hook(None);
    stack
        .log
        .append_exit_with_result(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(m2_blob),
        )
        .expect("record worker Moved exit with stop manifest");

    // Retrying stop answers M2 from the log without calling the worker again.
    let snaps_before = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&snap_id_of(&m2)),
        "expected stop retry to return M2 ({}), got: {body}",
        snap_id_of(&m2)
    );
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), snaps_before);

    // Default resume (no snapshot_id) resumes from M2.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000c4"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        stack
            .log
            .query_job(job)
            .create_request
            .expect("create request")
            .manifest_digest,
        m2
    );
}

#[test]
fn stop_snapshot_worker_first_and_api_first_orders_converge_to_identical_log_state() {
    let m2 = [0x44; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    // Order A (worker first): worker's Moved exit report carrying M2 lands in the log
    // BEFORE the API appends RecordManifestOwner and AppendExit.
    let stack_worker_first = InterceptingStack::start();
    let job_a = stack_worker_first.create_running("000000000000000000000000000000c5");
    stack_worker_first.worker.set_manifest(m2);
    let log_a = stack_worker_first.log.clone();
    let injected = Arc::new(AtomicBool::new(false));
    let injected_hook = Arc::clone(&injected);
    stack_worker_first
        .log_server
        .set_hook(Some(Box::new(move |_, msg| {
            if matches!(msg, ControlMessage::RecordManifestOwner { .. })
                && !injected_hook.swap(true, Ordering::AcqRel)
            {
                log_a
                    .append_exit_with_result(
                        TERM,
                        ExitRecord {
                            record_version: RECORD_VERSION,
                            job_id: job_a,
                            reason: ExitReason::Moved,
                            worker_id: WORKER,
                            epoch: PlacementEpoch(1),
                            attempt: Attempt(1),
                            exit_code: 0,
                            exited_at_unix_ms: 2,
                            cpu_usec_total: 0,
                            mem_byte_ms_total: 0,
                        },
                        Some(m2_blob),
                    )
                    .expect("worker-first exit report");
            }
            InterceptAction::Pass
        })));
    let (status_a, body_a) = http(
        stack_worker_first.api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{}/snapshot", job_a),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status_a, 200, "{body_a}");
    assert!(body_a.contains(&snap_id_of(&m2)), "{body_a}");
    assert!(injected.load(Ordering::Acquire));

    // Order B (API first): API runs RecordManifestOwner and AppendExit(Moved, Some(M2)),
    // returns 200 with M2, and THEN the worker's Moved exit report carrying M2 lands.
    let stack_api_first = InterceptingStack::start();
    let job_b = stack_api_first.create_running("000000000000000000000000000000c5");
    stack_api_first.worker.set_manifest(m2);
    let (status_b, body_b) = http(
        stack_api_first.api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{}/snapshot", job_b),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status_b, 200, "{body_b}");
    assert!(body_b.contains(&snap_id_of(&m2)), "{body_b}");
    let dup = stack_api_first
        .log
        .append_exit_with_result(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job_b,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(m2_blob),
        )
        .expect("worker-second exit report deduplicates cleanly");
    assert!(matches!(
        dup,
        rvisor_infra_log::ExitOutcome::Deduplicated { .. }
    ));

    // Both orders produce the same log state (modulo timestamp of the exit record).
    let qa = stack_worker_first.log.query_job(job_a);
    let qb = stack_api_first.log.query_job(job_b);
    assert_eq!(qa.state, JobState::Exited);
    assert_eq!(qa.state, qb.state);
    assert_eq!(qa.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(qa.exit.map(|e| e.reason), qb.exit.map(|e| e.reason));
    assert_eq!(qa.last_snapshot, Some(m2));
    assert_eq!(qa.last_snapshot, qb.last_snapshot);
    assert_eq!(qa.last_snapshot_incarnation, 1);
    assert_eq!(qa.last_snapshot_incarnation, qb.last_snapshot_incarnation);
    assert_eq!(qa.result, None);
    assert_eq!(qa.result, qb.result);
    let tenant_id = qa.create_request.expect("create request").tenant_id;
    assert_eq!(
        tenant_id,
        qb.create_request.expect("create request").tenant_id
    );
    assert!(stack_worker_first.log.manifest_owned(tenant_id, &m2));
    assert!(stack_api_first.log.manifest_owned(tenant_id, &m2));
    assert_eq!(
        stack_worker_first.log.live_job_roots(),
        stack_api_first.log.live_job_roots()
    );
}

#[test]
fn late_live_snapshot_owner_record_after_stop_exit_does_not_overwrite_last_snapshot() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000c6");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");
    let m1 = [0x51; 32];
    let m2 = [0x52; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    // Live snapshot M1 commits at the worker, but its RecordManifestOwner(M1) is delayed until
    // AFTER a stop commits M2 and records the Moved exit carrying M2.
    stack.worker.set_manifest(m1);
    let stop_injected = Arc::new(AtomicBool::new(false));
    let stop_injected_hook = Arc::clone(&stop_injected);
    stack.log_server.set_hook(Some(Box::new(move |log, msg| {
        if matches!(
            msg,
            ControlMessage::RecordManifestOwner { manifest, .. } if *manifest == m1
        ) && !stop_injected_hook.swap(true, Ordering::AcqRel)
        {
            log.append_exit_with_result(
                TERM,
                ExitRecord {
                    record_version: RECORD_VERSION,
                    job_id: job,
                    reason: ExitReason::Moved,
                    worker_id: WORKER,
                    epoch: PlacementEpoch(1),
                    attempt: Attempt(1),
                    exit_code: 0,
                    exited_at_unix_ms: 2,
                    cpu_usec_total: 0,
                    mem_byte_ms_total: 0,
                },
                Some(m2_blob),
            )
            .expect("stop exit with M2 lands before delayed M1 owner record");
        }
        InterceptAction::Pass
    })));

    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"fork"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&snap_id_of(&m1)), "{body}");
    assert!(stop_injected.load(Ordering::Acquire));

    // Ownership of M1 is still recorded, but last_snapshot stays M2.
    stack.log_server.set_hook(None);
    let q = stack.log.query_job(job);
    let tenant_id = q.create_request.expect("create request").tenant_id;
    assert!(stack.log.manifest_owned(tenant_id, &m1));
    assert!(stack.log.manifest_owned(tenant_id, &m2));
    assert_eq!(q.last_snapshot, Some(m2));
    assert_eq!(q.last_snapshot_incarnation, 1);

    // Retried stop answers M2 (never rolled back to M1).
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&snap_id_of(&m2)),
        "expected retried stop to answer M2 ({}), got: {body}",
        snap_id_of(&m2)
    );

    // Default resume (no snapshot_id) resumes from M2.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000c7"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        stack
            .log
            .query_job(job)
            .create_request
            .expect("create request")
            .manifest_digest,
        m2
    );
}

#[test]
fn late_live_snapshot_owner_between_stop_owner_and_api_exit_keeps_stop_manifest() {
    let stack = InterceptingStack::start();
    let job = stack.create_running("000000000000000000000000000000c8");
    let id = job.to_string();
    let path = format!("/v1/sandboxes/{id}/snapshot");
    let m1 = [0x61; 32];
    let m2 = [0x62; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    // Order O2 -> O1 -> A -> W:
    // API stop commits O2 (RecordManifestOwner(M2)), then delayed live snapshot O1
    // (RecordManifestOwner(M1)) lands while the job is still live, then API stop runs A
    // (AppendExit(Moved, Some(M2))), and finally worker report W (Moved, Some(M2)) arrives.
    stack.worker.set_manifest(m2);
    let o1_injected = Arc::new(AtomicBool::new(false));
    let o1_injected_hook = Arc::clone(&o1_injected);
    stack.log_server.set_hook(Some(Box::new(move |log, msg| {
        if matches!(msg, ControlMessage::AppendExit { .. })
            && !o1_injected_hook.swap(true, Ordering::AcqRel)
        {
            let before_o1 = log.query_job(job);
            assert!(
                before_o1.state.is_live(),
                "job must still be live after O2 and before A"
            );
            assert_eq!(before_o1.last_snapshot, Some(m2));
            log.record_manifest_owner(job, m1, 1)
                .expect("delayed live snapshot O1 lands while job is still live");
            assert_eq!(log.query_job(job).last_snapshot, Some(m1));
        }
        InterceptAction::Pass
    })));

    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&snap_id_of(&m2)), "{body}");
    assert!(o1_injected.load(Ordering::Acquire));

    // Worker's delayed Moved exit report carrying M2 (W) deduplicates cleanly.
    stack.log_server.set_hook(None);
    let dup = stack
        .log
        .append_exit_with_result(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: job,
                reason: ExitReason::Moved,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 2,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
            Some(m2_blob),
        )
        .expect("worker exit report W deduplicates");
    assert!(matches!(
        dup,
        rvisor_infra_log::ExitOutcome::Deduplicated { .. }
    ));

    let q = stack.log.query_job(job);
    let tenant_id = q.create_request.expect("create request").tenant_id;
    assert_eq!(q.state, JobState::Exited);
    assert_eq!(q.exit.map(|e| e.reason), Some(ExitReason::Moved));
    assert_eq!(q.last_snapshot, Some(m2));
    assert_eq!(q.last_snapshot_incarnation, 1);
    assert!(stack.log.manifest_owned(tenant_id, &m1));
    assert!(stack.log.manifest_owned(tenant_id, &m2));

    // Retried stop answers M2 without calling the worker again.
    let snaps_before = stack.worker.snapshots.lock().unwrap().len();
    let (status, body) = http(stack.api.local_addr(), "POST", &path, r#"{"mode":"stop"}"#);
    assert_eq!(status, 200, "{body}");
    assert!(
        body.contains(&snap_id_of(&m2)),
        "expected retried stop to answer M2 ({}), got: {body}",
        snap_id_of(&m2)
    );
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), snaps_before);

    // Default resume (no snapshot_id) resumes from M2.
    let (status, body) = http_idem(
        stack.api.local_addr(),
        None,
        "POST",
        &resume_path(job),
        Some("000000000000000000000000000000c9"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    assert_eq!(
        stack
            .log
            .query_job(job)
            .create_request
            .expect("create request")
            .manifest_digest,
        m2
    );
}

#[test]
fn stop_and_delayed_live_snapshot_all_twelve_orders_converge_to_stop_manifest() {
    #[derive(Copy, Clone, Debug, Eq, PartialEq)]
    enum Step {
        O1,
        O2,
        A,
        W,
    }

    let items = [Step::O1, Step::O2, Step::A, Step::W];
    let mut orders = Vec::new();
    for i0 in 0..4 {
        for i1 in 0..4 {
            if i1 == i0 {
                continue;
            }
            for i2 in 0..4 {
                if i2 == i0 || i2 == i1 {
                    continue;
                }
                let i3 = 6 - i0 - i1 - i2;
                let perm = [items[i0], items[i1], items[i2], items[i3]];
                let o2_pos = perm.iter().position(|&s| s == Step::O2).unwrap();
                let a_pos = perm.iter().position(|&s| s == Step::A).unwrap();
                if o2_pos < a_pos {
                    orders.push(perm);
                }
            }
        }
    }
    assert_eq!(orders.len(), 12);

    let m1 = [0x71; 32];
    let m2 = [0x72; 32];
    let m2_blob = BlobId::new(
        BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
        m2,
    );

    for (idx, order) in orders.iter().enumerate() {
        let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
        let req = rvisor_protocol::JobCreateRequest {
            gpu_count: 0,
            gpu_kind: rvisor_protocol::GpuKind::ANY,
            record_version: RECORD_VERSION,
            blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
            kind: rvisor_protocol::JobKind::Sandbox,
            runtime: rvisor_protocol::JobRuntime::Warden,
            shape_class: 1,
            tenant_id: TENANT_A,
            request_id: [idx as u8 + 1; 16],
            manifest_digest: [0u8; 32],
            spec_digest: [0xaa; 32],
            cpu_millis: 500,
            memory_mib: 256,
            deadline_unix_ms: 60_000,
            flags: rvisor_protocol::CreateFlags::new(
                CreateMode::Create,
                JobTier::OnDemand,
                rvisor_protocol::PreemptionOutcome::Terminate,
                false,
            ),
            policy_id: 0,
            affinity_hint: rvisor_protocol::AffinityHint::default(),
            job_id: JobId::ZERO,
            batch_start_deadline_unix_ms: 0,
            expected_incarnation: 0,
            environment_id: 0,
            mesh_ids: [0; 4],
            attribution_id: [0; 16],
            origin_request_id: [0; 16],
        };
        let job = log.append_create(None, req, 1_000).expect("create").job_id;
        log.append_placement(
            TERM,
            PlacementRecord::assigned(job, WORKER, Attempt(1), PlacementEpoch(1), 0, 1_001, 1_000),
        )
        .expect("placement");
        log.report_ready(ReadyReport {
            job_id: job,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: "unix:///run/rvisor/w.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });

        let api_exit = ExitRecord {
            record_version: RECORD_VERSION,
            job_id: job,
            reason: ExitReason::Moved,
            worker_id: WORKER,
            epoch: PlacementEpoch(1),
            attempt: Attempt(1),
            exit_code: 0,
            exited_at_unix_ms: 1_010,
            cpu_usec_total: 0,
            mem_byte_ms_total: 0,
        };
        let worker_exit = ExitRecord {
            exited_at_unix_ms: 1_011,
            ..api_exit
        };

        let mut recorded_count = 0usize;
        let mut dedup_count = 0usize;
        for step in order {
            match step {
                Step::O1 => {
                    log.record_manifest_owner(job, m1, 1)
                        .unwrap_or_else(|e| panic!("order {order:?}: O1 failed: {e}"));
                }
                Step::O2 => {
                    log.record_manifest_owner(job, m2, 1)
                        .unwrap_or_else(|e| panic!("order {order:?}: O2 failed: {e}"));
                }
                Step::A => match log
                    .append_exit_with_result(TERM, api_exit, Some(m2_blob))
                    .unwrap_or_else(|e| panic!("order {order:?}: A failed: {e}"))
                {
                    ExitOutcome::Recorded { .. } => recorded_count += 1,
                    ExitOutcome::Deduplicated { .. } => dedup_count += 1,
                    other => panic!("order {order:?}: unexpected outcome for A: {other:?}"),
                },
                Step::W => match log
                    .append_exit_with_result(TERM, worker_exit, Some(m2_blob))
                    .unwrap_or_else(|e| panic!("order {order:?}: W failed: {e}"))
                {
                    ExitOutcome::Recorded { .. } => recorded_count += 1,
                    ExitOutcome::Deduplicated { .. } => dedup_count += 1,
                    other => panic!("order {order:?}: unexpected outcome for W: {other:?}"),
                },
            }
        }

        assert_eq!(
            (recorded_count, dedup_count),
            (1, 1),
            "order {order:?}: exactly one exit records and the second deduplicates"
        );
        let q = log.query_job(job);
        assert_eq!(q.state, JobState::Exited, "order {order:?}");
        assert_eq!(
            q.exit.map(|e| e.reason),
            Some(ExitReason::Moved),
            "order {order:?}"
        );
        assert_eq!(q.incarnation, 1, "order {order:?}");
        assert_eq!(q.last_snapshot, Some(m2), "order {order:?}");
        assert_eq!(
            q.last_snapshot_incarnation, q.incarnation,
            "order {order:?}"
        );
        assert_eq!(q.result, None, "order {order:?}");
        assert!(
            log.manifest_owned(TENANT_A, &m1),
            "order {order:?}: M1 owned"
        );
        assert!(
            log.manifest_owned(TENANT_A, &m2),
            "order {order:?}: M2 owned"
        );
    }
}

#[test]
fn vivid_snapshot_records_vivid_view_and_admits_resume_clone_fork_on_both_protocols() {
    let stack = Stack::start_with(true);
    let view_digest = [0x5au8; 32];
    stack
        .worker
        .set_vivid_view(Some("intel-icelake-v1".to_owned()), view_digest);

    let (status, body) = stack.post_as(
        KEY_A,
        "/v1/sandboxes?stream_shell=1",
        r#"{"runtime":"vivid"}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("invalid_request") && body.contains("stream_shell"),
        "{body}"
    );
    assert!(stack.log.list_jobs().is_empty());

    // Cold create with explicit cpu_tag succeeds.
    let (status, body) = stack.post_as(
        KEY_A,
        "/v1/sandboxes",
        r#"{"runtime":"vivid","cpu_tag":"intel-icelake-v1"}"#,
    );
    assert_eq!(status, 201, "{body}");
    let id = job_id_of(&body);
    stack.run(id, 1);
    let path = format!("/v1/sandboxes/{id}");
    let (status, body) = stack.post_as(
        KEY_A,
        &format!("{path}/exec"),
        r#"{"command":["hostname"]}"#,
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains(&format!(r#""stdout":"{id}""#)), "{body}");

    // Exec with snapshot remains refused on vivid.
    let (status, body) = stack.post_as(
        KEY_A,
        &format!("{path}/exec"),
        r#"{"command":["true"],"snapshot":true}"#,
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("vivid"), "{body}");

    // Tenant B still sees 404 on snapshot/fork/resume.
    for (p, req_body) in [
        (format!("{path}/snapshot"), "{}"),
        (format!("{path}/fork"), "{}"),
        (format!("{path}/resume"), "{}"),
    ] {
        let (status, body) = stack.post_as(KEY_B, &p, req_body);
        assert_eq!(status, 404, "{p}: {body}");
    }

    // Fork snapshot on Vivid succeeds and records VividSnapshotView in the shard log.
    let (status, body) = stack.post_as(KEY_A, &format!("{path}/snapshot"), "{}");
    assert_eq!(status, 200, "{body}");
    let snap_id = snap_id_of(&MANIFEST);
    assert!(body.contains(&snap_id), "{body}");
    let recorded_view = stack
        .log
        .query_snapshot_vivid_view(&MANIFEST)
        .expect("vivid view recorded in log");
    assert_eq!(recorded_view.cpu_tag.as_deref(), Some("intel-icelake-v1"));
    assert_eq!(recorded_view.machine_view_digest, view_digest);

    // Clone from Vivid snapshot succeeds and preserves runtime=vivid.
    let (status, body) = stack.post_as(
        KEY_A,
        &format!("/v1/snapshots/{snap_id}/clone"),
        r#"{"runtime":"vivid"}"#,
    );
    assert_eq!(status, 201, "vivid clone: {body}");
    let cloned_id = job_id_of(&body);
    let cloned = stack.log.query_job(cloned_id).create_request.unwrap();
    assert_eq!(cloned.runtime, rvisor_protocol::JobRuntime::Vivid);
    assert_eq!(cloned.manifest_digest, MANIFEST);

    // Fork from running Vivid sandbox succeeds.
    let fork_manifest = [0x33u8; 32];
    stack.worker.set_manifest(fork_manifest);
    let (status, body) = stack.post_as(KEY_A, &format!("{path}/fork"), "{}");
    assert_eq!(status, 201, "vivid fork: {body}");
    let forked_id = job_id_of(&body);
    let forked = stack.log.query_job(forked_id).create_request.unwrap();
    assert_eq!(forked.runtime, rvisor_protocol::JobRuntime::Vivid);
    assert_eq!(forked.manifest_digest, fork_manifest);
    assert_eq!(
        stack
            .log
            .query_snapshot_vivid_view(&fork_manifest)
            .expect("fork vivid view recorded")
            .machine_view_digest,
        view_digest
    );

    // RVRP Stop snapshot + RVRP Resume on Vivid both succeed.
    let stop_manifest = [0x44u8; 32];
    stack.worker.set_manifest(stop_manifest);
    let conn = ClientConn::connect(
        stack.api.rpc_addr().unwrap(),
        ClientConnectConfig::default(),
    )
    .unwrap();
    let client = EdgeServiceClient::new(conn);
    let opts = CallOptions::with_auth(KEY_A).with_deadline(Duration::from_secs(5));
    let snap_resp = client
        .snapshot_sandbox(
            &SnapshotSandboxRequest {
                job_id: id.to_string(),
                mode: RpcSnapshotMode::Stop,
            },
            &opts,
        )
        .expect("vivid RVRP stop snapshot");
    assert_eq!(snap_resp.manifest_digest, stop_manifest);
    assert_eq!(stack.log.query_job(id).state, JobState::Exited);

    let resumed = client
        .restore_sandbox(
            &RestoreSandboxRequest {
                request_id: [7; 16],
                manifest_digest: stop_manifest,
                mode: RestoreMode::Resume,
                job_id: id.to_string(),
                tier: RpcTier::Spot,
                preemption: RpcPreemption::Terminate,
                wait: false,
                cpu_millis: 0,
                memory_mib: 0,
                name: String::new(),
            },
            &opts,
        )
        .expect("vivid RVRP resume");
    assert_eq!(resumed.sandbox.job_id, id.to_string());
    let resumed_q = stack.log.query_job(id);
    assert_eq!(resumed_q.state, JobState::Pending);
    assert_eq!(
        resumed_q.create_request.unwrap().manifest_digest,
        stop_manifest
    );
}

#[test]
fn vivid_terminate_and_exit_release_tenant_quota() {
    let stack = Stack::start_with(true);
    let mut tenant = TenantRecord::new(30, "quota", TenantQuotaMode::HomeShard);
    tenant.on_demand = TierQuota::new(1, 100, 512);
    let registry = stack.api.tenants();
    registry.create_tenant(tenant).unwrap();
    let key = registry.issue_api_key(30, "create").unwrap().plaintext_key;
    let create = || stack.post_as(&key, "/v1/sandboxes", r#"{"runtime":"vivid"}"#);
    let (status, body) = create();
    assert_eq!(status, 201, "{body}");
    let id = job_id_of(&body);
    let (status, body) = create();
    assert_eq!(status, 403, "{body}");
    assert!(body.contains("concurrent_jobs"), "{body}");
    stack.run(id, 1);
    let (status, body) = stack.post_as(&key, &format!("/v1/sandboxes/{id}/terminate"), "{}");
    assert_eq!(status, 200, "{body}");
    assert_eq!(stack.worker.terminates.lock().unwrap()[0].job_id, id);
    stack
        .log
        .append_exit(
            TERM,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: id,
                reason: ExitReason::Killed,
                worker_id: WORKER,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_001,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    let (status, body) = create();
    assert_eq!(status, 201, "{body}");
    assert_ne!(job_id_of(&body), id);
}

#[test]
fn mock_worker_survives_stray_non_worker_connections() {
    let stack = Stack::start();
    let id = stack.create_running("{}");

    // Stray Raft-magic bytes (`RVRF`) matching #2274's sighting, a truncated header,
    // and a valid worker header with an undecodable payload must all be dropped without
    // panicking the stand-in worker thread.
    let bad_hdr = FrameHeader {
        version: rvisor_protocol::PROTOCOL_VERSION,
        msg_type: 0xFFFF,
        payload_len: 4,
        correlation_id: 99,
    }
    .encode();
    let mut bad_payload_frame = Vec::with_capacity(FrameHeader::WIRE_LEN + 4);
    bad_payload_frame.extend_from_slice(&bad_hdr);
    bad_payload_frame.extend_from_slice(&[0xDE, 0xAD, 0xBE, 0xEF]);

    for stray in [
        b"RVRF\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00".as_slice(),
        b"RV".as_slice(),
        bad_payload_frame.as_slice(),
    ] {
        let mut conn = TcpStream::connect(stack.worker.addr).expect("connect stray to mock worker");
        let _ = conn.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = conn.write_all(stray);
        let _ = conn.shutdown(std::net::Shutdown::Write);
        let mut sink = [0u8; 32];
        while matches!(conn.read(&mut sink), Ok(n) if n > 0) {}
    }

    // The stand-in worker must still be alive and answer subsequent API snapshot/fork calls.
    let (status, body) = stack.post(&format!("/v1/sandboxes/{id}/fork"), "{}");
    assert_eq!(status, 201, "{body}");
    assert_eq!(stack.worker.snapshots.lock().unwrap().len(), 1);
}

#[test]
fn http_resume_preserves_environment_id_and_mesh_ids() {
    let stack = Stack::start();
    let mesh_a = rvisor_protocol::MESH_ID_BIT | 17;
    let mesh_b = rvisor_protocol::MESH_ID_BIT | 99;
    let create_req = rvisor_protocol::JobCreateRequest {
        record_version: RECORD_VERSION,
        blob_tag: rvisor_protocol::BlobTag::new(
            rvisor_protocol::HashAlgorithm::Sha256Leaf,
            rvisor_protocol::BlobClass::Index,
        ),
        kind: rvisor_protocol::JobKind::Sandbox,
        runtime: rvisor_protocol::JobRuntime::Warden,
        gpu_count: 0,
        gpu_kind: rvisor_protocol::GpuKind::ANY,
        shape_class: 0,
        tenant_id: 0,
        request_id: [0xD1; 16],
        manifest_digest: [0; 32],
        spec_digest: [0xAB; 32],
        cpu_millis: 500,
        memory_mib: 256,
        deadline_unix_ms: 4_000_000_000_000,
        flags: rvisor_protocol::CreateFlags::new(
            rvisor_protocol::CreateMode::Create,
            rvisor_protocol::JobTier::OnDemand,
            rvisor_protocol::PreemptionOutcome::Move,
            false,
        ),
        policy_id: 0,
        affinity_hint: rvisor_protocol::AffinityHint::default(),
        job_id: JobId::ZERO,
        batch_start_deadline_unix_ms: 0,
        expected_incarnation: 0,
        environment_id: 23,
        mesh_ids: [mesh_a, mesh_b, 0, 0],
        attribution_id: [0; 16],
        origin_request_id: [0; 16],
    };
    let id = stack
        .log
        .append_create(None, create_req, 1_000)
        .expect("append create with env/meshes")
        .job_id;
    stack.run(id, 1);

    let (stop_status, stop_body) = stack.post(
        &format!("/v1/sandboxes/{id}/snapshot"),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(stop_status, 200, "{stop_body}");

    let (resume_status, resume_body) = stack.post_idem(
        &resume_path(id),
        "000000000000000000000000000000d2",
        &format!(r#"{{"snapshot_id":"{}"}}"#, manifest_snap_id()),
    );
    assert_eq!(resume_status, 201, "{resume_body}");

    let queried = stack.log.query_job(id);
    let resumed_req = queried
        .create_request
        .expect("resumed job must retain create_request");
    assert_eq!(resumed_req.environment_id, 23);
    assert_eq!(resumed_req.mesh_ids, [mesh_a, mesh_b, 0, 0]);
}

#[test]
fn create_validates_net_policy_header_and_size_at_submit_time() {
    use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, MemoryStore, hash_index};
    use rvisor_infra_api::{
        MAX_NET_POLICY_SPEC_BYTES, NET_POLICY_HEADER_LEN, NET_POLICY_SPEC_MAGIC,
        NET_POLICY_SPEC_VERSION, SpecStore,
    };

    let store = Arc::new(MemoryStore::new());
    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_spec_store(SpecStore::new(Arc::clone(&store) as Arc<dyn BlobStore>)),
    )
    .unwrap();

    let put_spec = |policy: Option<Vec<u8>>| -> [u8; 32] {
        let bytes = ColdBootSpec {
            image: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x42; 32],
            ),
            argv: vec!["/bin/true".into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: policy,
                ..Default::default()
            },
        }
        .encode()
        .unwrap();
        let id = hash_index(&bytes);
        store.put(&id, &bytes).unwrap();
        id.digest
    };

    let make_policy = |magic: [u8; 4], ver: u16, len: usize| -> Vec<u8> {
        let mut bytes = vec![0u8; len];
        if len >= 4 {
            bytes[0..4].copy_from_slice(&magic);
        }
        if len >= 6 {
            bytes[4..6].copy_from_slice(&ver.to_le_bytes());
        }
        bytes
    };

    // Invalid policies are refused by SpecStore validation, and public POST /v1/sandboxes
    // refuses `spec_digest` on runtime `rvisor` with 400 before touching the log.
    let spec_store = SpecStore::new(Arc::clone(&store) as Arc<dyn BlobStore>);
    for (label, policy) in [
        (
            "bad magic",
            make_policy(*b"BAD!", NET_POLICY_SPEC_VERSION, NET_POLICY_HEADER_LEN),
        ),
        (
            "bad version",
            make_policy(NET_POLICY_SPEC_MAGIC, 2, NET_POLICY_HEADER_LEN),
        ),
        (
            "too short",
            make_policy(
                NET_POLICY_SPEC_MAGIC,
                NET_POLICY_SPEC_VERSION,
                NET_POLICY_HEADER_LEN - 1,
            ),
        ),
        (
            "too long",
            make_policy(
                NET_POLICY_SPEC_MAGIC,
                NET_POLICY_SPEC_VERSION,
                MAX_NET_POLICY_SPEC_BYTES + 1,
            ),
        ),
    ] {
        let digest = put_spec(Some(policy));
        assert!(
            spec_store.check_stored_net_policy(digest).is_err(),
            "{label}: invalid net_policy must fail validation"
        );
        let (status, body) = http(
            api.local_addr(),
            "POST",
            "/v1/sandboxes",
            &format!(r#"{{"spec_digest":"{}"}}"#, hex(&digest)),
        );
        assert_eq!(status, 400, "{label}: {body}");
        assert!(body.contains("invalid_request"), "{label}: {body}");
    }
    assert!(
        log.list_jobs().is_empty(),
        "rejected submits must not append to log"
    );

    // Valid RVNP v1 header at both minimum and maximum size passes SpecStore validation.
    for len in [NET_POLICY_HEADER_LEN, MAX_NET_POLICY_SPEC_BYTES] {
        let digest = put_spec(Some(make_policy(
            NET_POLICY_SPEC_MAGIC,
            NET_POLICY_SPEC_VERSION,
            len,
        )));
        assert_eq!(
            spec_store.check_stored_net_policy(digest),
            Ok(true),
            "len={len}: valid net_policy must pass validation"
        );
    }
}

#[test]
fn fork_and_resume_inherit_parent_net_policy() {
    use rvisor_blob::{BlobStore, ColdBootOptions, ColdBootSpec, MemoryStore, hash_index};
    use rvisor_infra_api::{
        NET_POLICY_HEADER_LEN, NET_POLICY_SPEC_MAGIC, NET_POLICY_SPEC_VERSION, SpecStore,
    };

    let store = Arc::new(MemoryStore::new());
    let log = SharedShardLog::new(ShardLog::in_memory(0, TERM));
    let worker = MockWorker::start();
    log.register_worker(WorkerSummary {
        worker_id: WORKER,
        identity: "worker-42".into(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(11),
        total_cpu_millis: 8000,
        free_cpu_millis: 8000,
        total_memory_mib: 16384,
        free_memory_mib: 16384,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_spec_store(SpecStore::new(Arc::clone(&store) as Arc<dyn BlobStore>)),
    )
    .unwrap();

    let make_policy = |tag: u8| -> Vec<u8> {
        let mut bytes = vec![0u8; NET_POLICY_HEADER_LEN];
        bytes[0..4].copy_from_slice(&NET_POLICY_SPEC_MAGIC);
        bytes[4..6].copy_from_slice(&NET_POLICY_SPEC_VERSION.to_le_bytes());
        bytes[6] = tag;
        bytes
    };
    let put_spec = |argv: &str, policy: Option<Vec<u8>>| -> [u8; 32] {
        let bytes = ColdBootSpec {
            image: BlobId::new(
                BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                [0x55; 32],
            ),
            argv: vec![argv.into()],
            env: Vec::new(),
            tty: false,
            options: ColdBootOptions {
                net_policy: policy,
                ..Default::default()
            },
        }
        .encode()
        .unwrap();
        let id = hash_index(&bytes);
        store.put(&id, &bytes).unwrap();
        id.digest
    };

    let parent_policy = make_policy(1);
    let parent_spec = put_spec("/bin/parent", Some(parent_policy));
    let no_policy_spec = put_spec("/bin/child-no-policy", None);

    let parent = log
        .append_create(
            None,
            rvisor_protocol::JobCreateRequest {
                gpu_count: 0,
                gpu_kind: rvisor_protocol::GpuKind::ANY,
                record_version: RECORD_VERSION,
                blob_tag: BlobTag::new(HashAlgorithm::Sha256Leaf, BlobClass::Index),
                kind: rvisor_protocol::JobKind::Sandbox,
                runtime: rvisor_protocol::JobRuntime::Warden,
                shape_class: 0,
                tenant_id: 1,
                request_id: [0x21; 16],
                manifest_digest: [0; 32],
                spec_digest: parent_spec,
                cpu_millis: 1000,
                memory_mib: 512,
                deadline_unix_ms: u64::MAX,
                flags: rvisor_protocol::CreateFlags::new(
                    CreateMode::Create,
                    JobTier::OnDemand,
                    rvisor_protocol::PreemptionOutcome::Move,
                    false,
                ),
                policy_id: 0,
                affinity_hint: rvisor_protocol::AffinityHint::default(),
                job_id: JobId::ZERO,
                batch_start_deadline_unix_ms: 0,
                expected_incarnation: 0,
                environment_id: 0,
                mesh_ids: [0; 4],
                attribution_id: [0; 16],
                origin_request_id: [0; 16],
            },
            1_000,
        )
        .expect("seed parent with net_policy spec")
        .job_id;
    run_job(&log, parent, 1);
    worker.set_manifest([0xE1; 32]);

    // 1. Fork inherits the parent's exact spec_digest (including net_policy).
    let (status, body) = http_idem(
        api.local_addr(),
        None,
        "POST",
        &format!("/v1/sandboxes/{parent}/fork"),
        Some("00000000000000000000000000000202"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    let child_same = job_id_of(&body);
    assert_eq!(
        log.query_job(child_same)
            .create_request
            .unwrap()
            .spec_digest,
        parent_spec
    );

    // 2. Fork rejects caller-supplied spec_digest overrides (400), preserving parent net_policy.
    let (status, body) = http_idem(
        api.local_addr(),
        None,
        "POST",
        &format!("/v1/sandboxes/{parent}/fork"),
        Some("00000000000000000000000000000203"),
        &format!(r#"{{"spec_digest":"{}"}}"#, hex(&no_policy_spec)),
    );
    assert_eq!(status, 400, "{body}");
    assert!(body.contains("invalid_request"), "{body}");

    // 3. Stop parent and resume via explicit `/resume`: parent spec_digest (with net_policy)
    // is preserved on the resumed sandbox.
    worker.set_manifest([0xE4; 32]);
    let (status, body) = http(
        api.local_addr(),
        "POST",
        &format!("/v1/sandboxes/{parent}/snapshot"),
        r#"{"mode":"stop"}"#,
    );
    assert_eq!(status, 200, "{body}");
    let (status, body) = http_idem(
        api.local_addr(),
        None,
        "POST",
        &resume_path(parent),
        Some("00000000000000000000000000000206"),
        "{}",
    );
    assert_eq!(status, 201, "{body}");
    let resumed_digest = log.query_job(parent).create_request.unwrap().spec_digest;
    assert_eq!(resumed_digest, parent_spec);
}
