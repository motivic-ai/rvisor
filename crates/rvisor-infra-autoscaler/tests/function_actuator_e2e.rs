#![forbid(unsafe_code)]

//! Black-box integration test driving the real `rvisor-infra-api` binary through
//! `FunctionPoolActuator` + `HttpFunctionApiClient` with an in-memory `LogServer`
//! and a fake `FunctionQueueSource`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rvisor_infra_autoscaler::{
    FleetSignals, FunctionApiClient, FunctionDiscoveryConfig, FunctionPoolActuator,
    FunctionQueueSource, HttpFunctionApiClient, JsonValue, PoolLoad, parse_json,
};
use rvisor_infra_data::DataError;
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, JobKind, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

const ADMIN_KEY: &str = "fn-actuator-e2e-admin-key";
const SPEC_HEX_A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const SPEC_HEX_B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

use tempfile::TempDir;

fn temp_dir(label: &str) -> TempDir {
    tempfile::Builder::new()
        .prefix(&format!("rvisor-fn-actuator-e2e-{label}-"))
        .tempdir()
        .expect("create unique temp dir")
}

struct ChildGuard {
    label: &'static str,
    child: Option<Child>,
}

impl ChildGuard {
    fn spawn(label: &'static str, cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap_or_else(|e| panic!("failed to spawn {label}: {e}"));
        Self {
            label,
            child: Some(child),
        }
    }

    fn assert_still_running(&mut self) {
        if let Some(child) = self.child.as_mut()
            && let Some(status) = child.try_wait().expect("try_wait child")
        {
            let mut stderr = String::new();
            if let Some(mut err) = child.stderr.take() {
                let _ = err.read_to_string(&mut stderr);
            }
            self.child = None;
            panic!(
                "{} exited prematurely with {status}; stderr:\n{}",
                self.label,
                stderr.trim()
            );
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn ensure_rvisor_api_binary() -> &'static PathBuf {
    static BIN_PATH: OnceLock<PathBuf> = OnceLock::new();
    BIN_PATH.get_or_init(|| {
        let mut cmd = Command::new(env!("CARGO"));
        cmd.args([
            "build",
            "-p",
            "rvisor-infra-api",
            "--bin",
            "rvisor-infra-api",
            "--message-format=json",
        ]);
        if !cfg!(debug_assertions) {
            cmd.arg("--release");
        }
        let output = cmd
            .output()
            .expect("invoke cargo build for rvisor-infra-api");
        assert!(
            output.status.success(),
            "failed to build rvisor-infra-api binary: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().rev() {
            let Ok(val) = parse_json(line) else {
                continue;
            };
            let Some(obj) = val.as_object() else {
                continue;
            };
            if obj.get("reason").and_then(|v| v.as_str()) != Some("compiler-artifact") {
                continue;
            }
            let target_name = obj
                .get("target")
                .and_then(|t| t.as_object())
                .and_then(|t| t.get("name"))
                .and_then(|v| v.as_str());
            if target_name == Some("rvisor-infra-api")
                && let Some(exec) = obj.get("executable").and_then(|v| v.as_str())
            {
                return PathBuf::from(exec);
            }
        }
        panic!("could not locate rvisor-infra-api executable in cargo build output");
    })
}

fn wait_for_addr_file(addr_file: &Path, child: &mut ChildGuard, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        child.assert_still_running();
        if let Ok(raw) = fs::read_to_string(addr_file) {
            let trimmed = raw.trim();
            if !trimmed.is_empty()
                && let Ok(addr) = trimmed.parse::<SocketAddr>()
            {
                return addr;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
    child.assert_still_running();
    panic!(
        "timed out after {timeout:?} waiting for addr file {}",
        addr_file.display()
    );
}

struct MockTerminateWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl MockTerminateWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let recv_c = Arc::clone(&received);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        let mut hdr_buf = [0u8; FrameHeader::WIRE_LEN];
                        if stream.read_exact(&mut hdr_buf).is_err() {
                            continue;
                        }
                        let hdr = FrameHeader::decode(&hdr_buf).expect("decode worker header");
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let (_, msg) =
                            WorkerMessage::decode_frame(&full).expect("decode worker msg");
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status: TerminateStatus::Delivered,
                            });
                            let wire = reply
                                .encode_frame(hdr.correlation_id)
                                .expect("encode TerminateResponse");
                            let _ = stream.write_all(&wire);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            addr,
            received,
            stop,
            handle: Some(handle),
        }
    }

    fn received_job_ids(&self) -> Vec<JobId> {
        self.received
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.job_id)
            .collect()
    }
}

impl Drop for MockTerminateWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn http_call(
    addr: SocketAddr,
    method: &str,
    path: &str,
    auth: Option<&str>,
    body: Option<&str>,
) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).expect("connect to rvisor-infra-api");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let auth_hdr = auth.map_or(String::new(), |k| format!("Authorization: Bearer {k}\r\n"));
    let body_str = body.unwrap_or("");
    let ct_hdr = if body.is_some() {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: {addr}\r\n{auth_hdr}{ct_hdr}\
         Accept: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body_str}",
        body_str.len()
    );
    stream.write_all(req.as_bytes()).expect("write request");
    let mut resp = String::new();
    stream.read_to_string(&mut resp).expect("read response");
    let status = resp
        .split_whitespace()
        .nth(1)
        .expect("HTTP status code")
        .parse::<u16>()
        .expect("numeric status");
    let (_, resp_body) = resp.split_once("\r\n\r\n").unwrap_or(("", ""));
    (status, resp_body.to_owned())
}

struct FakeQueueSource {
    now: Instant,
    loads: HashMap<u64, PoolLoad>,
}

impl FakeQueueSource {
    fn new(now: Instant) -> Self {
        Self {
            now,
            loads: HashMap::new(),
        }
    }

    fn set(&mut self, queue_object_id: u64, load: PoolLoad, now: Instant) {
        self.now = now;
        self.loads.insert(queue_object_id, load);
    }
}

impl FunctionQueueSource for FakeQueueSource {
    fn poll_queue(&mut self, queue_object_id: u64) -> Result<(PoolLoad, Instant), DataError> {
        self.loads
            .get(&queue_object_id)
            .copied()
            .map(|load| (load, self.now))
            .ok_or_else(|| {
                DataError::InvalidArgument(format!("missing queue stats for {queue_object_id}"))
            })
    }
}

fn idle_load() -> PoolLoad {
    PoolLoad::Function {
        queued: 0,
        in_flight: 0,
        oldest_queued_age: None,
    }
}

fn json_u64(obj: &JsonValue, field: &str) -> u64 {
    obj.as_object()
        .and_then(|m| m.get(field))
        .and_then(JsonValue::as_u64)
        .unwrap_or_else(|| panic!("missing integer field `{field}` in {obj:?}"))
}

#[test]
fn real_api_scales_up_on_backlog_stops_when_idle_and_retires_draining_revision() {
    let dir = temp_dir("scale-and-retire");
    let addr_file = dir.path().join("api.addr");
    let internal_addr_file = dir.path().join("api-internal.addr");

    let log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let worker = MockTerminateWorker::start();
    log.register_worker(WorkerSummary {
        worker_id: 42,
        identity: "fn-actuator-e2e-worker".into(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 16_000,
        free_cpu_millis: 16_000,
        total_memory_mib: 32_768,
        free_memory_mib: 32_768,
        reclaimable: false,
        draining: false,
        active_jobs: 0,
    });
    let log_server = LogServer::bind("127.0.0.1:0", log.clone()).expect("bind log server");

    let bin = ensure_rvisor_api_binary();
    let mut cmd = Command::new(bin);
    cmd.args([
        "--listen",
        "127.0.0.1:0",
        "--internal-listen",
        "127.0.0.1:0",
        "--log",
        &log_server.local_addr().to_string(),
        "--addr-file",
        addr_file.to_str().unwrap(),
        "--internal-addr-file",
        internal_addr_file.to_str().unwrap(),
        "--api-key",
        ADMIN_KEY,
        "--ready-timeout-ms",
        "500",
    ]);
    let mut api_child = ChildGuard::spawn("rvisor-infra-api", &mut cmd);
    let api_addr = wait_for_addr_file(&addr_file, &mut api_child, Duration::from_secs(10));
    let internal_addr =
        wait_for_addr_file(&internal_addr_file, &mut api_child, Duration::from_secs(10));

    // Create a min_replicas=0 function pool with a valid spec_digest.
    let (status, create_body) = http_call(
        api_addr,
        "POST",
        "/v1/functions",
        Some(ADMIN_KEY),
        Some(&format!(
            r#"{{"name":"echo-fn","spec_digest":"{SPEC_HEX_A}","min_replicas":0,"max_replicas":4,"target_concurrency":2,"scaleup_window_ms":0,"scaledown_window_ms":5000}}"#
        )),
    );
    assert_eq!(status, 201, "create function failed: {create_body}");

    let mut api_cfg = FunctionDiscoveryConfig::new(internal_addr);
    api_cfg.admin_token = Some(ADMIN_KEY.to_owned());
    let mut api_client =
        HttpFunctionApiClient::new(api_cfg).expect("construct HttpFunctionApiClient");
    let discovered_rev1 = api_client.list_functions().expect("discover rev 1");
    assert_eq!(discovered_rev1.len(), 1);
    let rev1_queue_id = discovered_rev1[0].queue_object_id;
    assert_ne!(rev1_queue_id, 0);

    let t0 = Instant::now();
    let base_unix_ms = 1_700_000_000_000u64;
    let mut queues = FakeQueueSource::new(t0);
    let mut actuator = FunctionPoolActuator::new(false);

    // 1. Backlog arrives -> actuator scales from 0 to 2 and API creates 2 Function jobs.
    queues.set(
        rev1_queue_id,
        PoolLoad::Function {
            queued: 4,
            in_flight: 0,
            oldest_queued_age: Some(Duration::from_millis(500)),
        },
        t0,
    );
    let mut fleet = FleetSignals::new(base_unix_ms);
    let r1 = actuator.run_round(
        &mut api_client,
        &mut queues,
        t0,
        base_unix_ms,
        &mut fleet,
        || false,
    );
    assert_eq!(r1.discovered, 1);
    assert_eq!(r1.posts_sent, 1);
    assert_eq!(r1.posts_failed, 0);
    assert_eq!(r1.posts_refused, 0);
    assert_eq!(r1.samples_skipped, 0);

    let jobs = log.list_jobs();
    assert_eq!(jobs.len(), 2, "expected 2 created function replica jobs");
    for job in &jobs {
        let q = log.query_job(job.job_id);
        let req = q.create_request.expect("create request");
        assert_eq!(req.kind, JobKind::Function);
    }
    let created_ids: Vec<JobId> = jobs.iter().map(|j| j.job_id).collect();

    let (st, status_body) = http_call(
        api_addr,
        "GET",
        "/v1/functions/echo-fn/status?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200, "status failed: {status_body}");
    let status_json = parse_json(&status_body).expect("parse status json");
    let revs = status_json
        .as_object()
        .and_then(|m| m.get("revisions"))
        .and_then(JsonValue::as_array)
        .expect("revisions array");
    assert_eq!(revs.len(), 1);
    assert_eq!(json_u64(&revs[0], "revision"), 1);
    assert_eq!(json_u64(&revs[0], "desired"), 2);
    assert_eq!(json_u64(&revs[0], "starting"), 2);
    assert_eq!(json_u64(&revs[0], "ready"), 0);
    assert_eq!(json_u64(&revs[0], "stopping"), 0);
    assert_eq!(json_u64(&revs[0], "queued"), 4);
    assert_eq!(json_u64(&revs[0], "in_flight"), 0);
    assert_eq!(json_u64(&revs[0], "oldest_queued_age_ms"), 500);
    assert_eq!(json_u64(&revs[0], "sampled_at_unix_ms"), base_unix_ms);

    // 2. Simulate placement and readiness on the registered worker so the API can
    //    both report ready=2 and later deliver TerminateRequests to that worker.
    for &job_id in &created_ids {
        log.append_placement(
            LeaderTerm(1),
            PlacementRecord::assigned(job_id, 42, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .expect("append placement");
        log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: format!("unix:///tmp/fn-{}-{}.sock", job_id.shard, job_id.sequence),
            error_code: 0,
            error_message: String::new(),
        });
    }

    // Active work holds at desired=2 without posting again before refresh.
    let t1 = t0 + Duration::from_secs(1);
    queues.set(
        rev1_queue_id,
        PoolLoad::Function {
            queued: 0,
            in_flight: 4,
            oldest_queued_age: None,
        },
        t1,
    );
    let mut fleet2 = FleetSignals::new(base_unix_ms + 1_000);
    let r2 = actuator.run_round(
        &mut api_client,
        &mut queues,
        t1,
        base_unix_ms + 1_000,
        &mut fleet2,
        || false,
    );
    assert_eq!(r2.posts_sent, 0);

    let (st, ready_body) = http_call(
        api_addr,
        "GET",
        "/v1/functions/echo-fn/status?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200);
    let ready_json = parse_json(&ready_body).expect("parse ready status");
    let ready_rev = &ready_json
        .as_object()
        .unwrap()
        .get("revisions")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(json_u64(ready_rev, "ready"), 2);
    assert_eq!(json_u64(ready_rev, "starting"), 0);

    // 3. Backlog clears: inside the 5s scale-down stabilisation window, replicas stay running.
    let t2 = t0 + Duration::from_secs(2);
    queues.set(rev1_queue_id, idle_load(), t2);
    let mut fleet3 = FleetSignals::new(base_unix_ms + 2_000);
    let r3 = actuator.run_round(
        &mut api_client,
        &mut queues,
        t2,
        base_unix_ms + 2_000,
        &mut fleet3,
        || false,
    );
    assert_eq!(r3.posts_sent, 0);
    assert!(worker.received_job_ids().is_empty());

    // 4. After the 5s scale-down window elapses, actuator scales to 0 and API terminates both jobs.
    let t3 = t0 + Duration::from_secs(8);
    queues.set(rev1_queue_id, idle_load(), t3);
    let mut fleet4 = FleetSignals::new(base_unix_ms + 8_000);
    let r4 = actuator.run_round(
        &mut api_client,
        &mut queues,
        t3,
        base_unix_ms + 8_000,
        &mut fleet4,
        || false,
    );
    assert_eq!(r4.posts_sent, 1);
    assert_eq!(r4.posts_failed, 0);
    assert_eq!(r4.posts_refused, 0);

    let terminated: HashSet<JobId> = worker.received_job_ids().into_iter().collect();
    let expected: HashSet<JobId> = created_ids.iter().copied().collect();
    assert_eq!(
        terminated, expected,
        "expected API to terminate both created replica jobs"
    );

    // Worker reports both jobs exited; status now shows 0 replicas across all buckets.
    for &job_id in &created_ids {
        log.append_exit(
            LeaderTerm(1),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 42,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: base_unix_ms + 8_500,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append exit");
    }

    let (st, idle_body) = http_call(
        api_addr,
        "GET",
        "/v1/functions/echo-fn/status?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200);
    let idle_json = parse_json(&idle_body).expect("parse idle status");
    let idle_rev = &idle_json
        .as_object()
        .unwrap()
        .get("revisions")
        .unwrap()
        .as_array()
        .unwrap()[0];
    assert_eq!(json_u64(idle_rev, "desired"), 0);
    assert_eq!(json_u64(idle_rev, "starting"), 0);
    assert_eq!(json_u64(idle_rev, "ready"), 0);
    assert_eq!(json_u64(idle_rev, "stopping"), 0);

    // 5. Roll to revision 2; idle non-current revision 1 is retired via DELETE.
    let (st, patch_body) = http_call(
        api_addr,
        "PATCH",
        "/v1/functions/echo-fn",
        Some(ADMIN_KEY),
        Some(&format!(r#"{{"spec_digest":"{SPEC_HEX_B}"}}"#)),
    );
    assert_eq!(st, 200, "patch function failed: {patch_body}");
    let discovered_revs = api_client.list_functions().expect("discover rev 2");
    let rev2_queue_id = discovered_revs
        .iter()
        .find(|f| f.revision == 2)
        .expect("rev 2 discovered")
        .queue_object_id;
    assert_ne!(rev2_queue_id, rev1_queue_id);
    let t4 = t0 + Duration::from_secs(9);
    queues.set(rev1_queue_id, idle_load(), t4);
    queues.set(rev2_queue_id, idle_load(), t4);

    let mut fleet5 = FleetSignals::new(base_unix_ms + 9_000);
    let r5 = actuator.run_round(
        &mut api_client,
        &mut queues,
        t4,
        base_unix_ms + 9_000,
        &mut fleet5,
        || false,
    );
    assert_eq!(r5.revisions_retired, 1);

    let (st, after_retire_body) = http_call(
        api_addr,
        "GET",
        "/v1/functions/echo-fn/status?tenant_id=1",
        Some(ADMIN_KEY),
        None,
    );
    assert_eq!(st, 200);
    let after_retire_json = parse_json(&after_retire_body).expect("parse after-retire status");
    let after_revs = after_retire_json
        .as_object()
        .unwrap()
        .get("revisions")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(after_revs.len(), 1, "revision 1 should be retired");
    assert_eq!(json_u64(&after_revs[0], "revision"), 2);

    api_child.assert_still_running();
}
