#![forbid(unsafe_code)]

//! Comprehensive unit & integration tests for `rvisor-infra-api` (Package N2).
//!
//! Exercises:
//! - Remote `LogServer` create, resume, idempotent retry, and `wait_ready` (JSON & plain text)
//! - Direct `WorkerMessage::TerminateRequest` TCP routing to mock workers verifying wire fields
//! - `GET /v1/sandboxes/<id>` exit status (`exit_code`, `exit_count=1`), `GET /v1/sandboxes`, `GET /internal/v1/workers`
//! - Guest exec validation and reserved fork route
//! - Bearer authentication (`--api-key` and `RVISOR_API_KEY`) and explicit `--log` 503 behavior
//! - HTTP/1.1 keep-alive, pipelining, chunked bodies, size limits (`413`/`431`), and prompt shutdown

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{ApiBackend, ApiConfig, ApiServer};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{LogServer, ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateRequest, TerminateResponse,
    TerminateStatus, WorkerMessage,
};

fn temp_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(&format!("{prefix}-"))
        .tempdir()
        .expect("create temp dir")
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn spawn(cmd: &mut Command) -> Self {
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn rvisor-infra-api");
        Self(Some(child))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn wait_for_addr_file(path: &Path, timeout: Duration) -> SocketAddr {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if let Ok(content) = fs::read_to_string(path)
            && let Ok(addr) = content.trim().parse::<SocketAddr>()
        {
            return addr;
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("addr file {} was not written in time", path.display());
}

struct RawHttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl RawHttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

fn http_send(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: &str,
) -> RawHttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect to API");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(10)))
        .unwrap();

    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\n");
    for &(k, v) in extra_headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    ));
    stream.write_all(req.as_bytes()).expect("write request");

    let mut reader = BufReader::new(stream);
    read_one_http_response(&mut reader)
}

fn read_one_http_response<R: BufRead>(reader: &mut R) -> RawHttpResp {
    let mut status_line = String::new();
    let n = reader
        .read_line(&mut status_line)
        .expect("read status line");
    assert!(n > 0, "unexpected EOF reading status line");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("invalid status line: {status_line:?}"));

    let mut headers = Vec::new();
    let mut content_length = 0usize;
    loop {
        let mut line = String::new();
        let hn = reader.read_line(&mut line).expect("read header line");
        assert!(hn > 0, "unexpected EOF in headers");
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        let (k, v) = trimmed.split_once(':').expect("header colon");
        if k.eq_ignore_ascii_case("content-length") {
            content_length = v.trim().parse::<usize>().expect("parse Content-Length");
        }
        headers.push((k.trim().to_owned(), v.trim().to_owned()));
    }

    let mut body_bytes = vec![0u8; content_length];
    reader
        .read_exact(&mut body_bytes)
        .expect("read response body");
    let body = String::from_utf8(body_bytes).expect("utf-8 body");
    RawHttpResp {
        status,
        headers,
        body,
    }
}

struct MockWorker {
    addr: SocketAddr,
    received: Arc<Mutex<Vec<TerminateRequest>>>,
    next_status: Arc<Mutex<TerminateStatus>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start(initial_status: TerminateStatus) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();

        let received = Arc::new(Mutex::new(Vec::new()));
        let next_status = Arc::new(Mutex::new(initial_status));
        let stop = Arc::new(AtomicBool::new(false));

        let recv_c = Arc::clone(&received);
        let stat_c = Arc::clone(&next_status);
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
                        let Ok(hdr) = FrameHeader::decode(&hdr_buf) else {
                            continue;
                        };
                        let mut full =
                            Vec::with_capacity(FrameHeader::WIRE_LEN + hdr.payload_len as usize);
                        full.extend_from_slice(&hdr_buf);
                        let mut payload = vec![0u8; hdr.payload_len as usize];
                        if stream.read_exact(&mut payload).is_err() {
                            continue;
                        }
                        full.extend_from_slice(&payload);
                        let Ok((_, msg)) = WorkerMessage::decode_frame(&full) else {
                            continue;
                        };
                        if let WorkerMessage::TerminateRequest(req) = msg {
                            recv_c.lock().unwrap().push(req);
                            let status = *stat_c.lock().unwrap();
                            let reply = WorkerMessage::TerminateResponse(TerminateResponse {
                                job_id: req.job_id,
                                status,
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
            next_status,
            stop,
            handle: Some(handle),
        }
    }

    fn set_status(&self, status: TerminateStatus) {
        *self.next_status.lock().unwrap() = status;
    }

    fn take_received(&self) -> Vec<TerminateRequest> {
        std::mem::take(&mut *self.received.lock().unwrap())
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

#[test]
fn remote_log_create_resume_idempotency_and_wait_ready_json_and_text() {
    let tmp = temp_dir("rvisor-api-remote-create");
    let shard = ShardLog::open(tmp.path(), 0, LeaderTerm(3)).expect("open shard log");
    let shared_log = SharedShardLog::new(shard);
    let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log server");

    let api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_server.local_addr()),
    ))
    .expect("start api");
    let addr = api.local_addr();

    // 1. /healthz plain text and JSON
    let h_txt = http_send(addr, "GET", "/healthz", &[], "");
    assert_eq!(h_txt.status, 200);
    assert_eq!(h_txt.body, "ok\n");
    assert_eq!(
        h_txt.header("content-type"),
        Some("text/plain; charset=utf-8")
    );

    let h_json = http_send(
        addr,
        "GET",
        "/healthz",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(h_json.status, 200);
    assert_eq!(h_json.header("content-type"), Some("application/json"));
    assert_eq!(h_json.body.trim(), r#"{"status":"ok"}"#);
    assert!(
        h_json.header("x-rvisor-binary-version").is_none(),
        "public listener must not emit X-Rvisor-Binary-Version"
    );

    // /v1/version is removed from public listener; /internal/v1/version lives on internal_addr().
    let pub_ver = http_send(addr, "GET", "/v1/version", &[], "");
    assert_eq!(pub_ver.status, 404, "body={}", pub_ver.body);
    let int_ver = http_send(
        api.internal_addr(),
        "GET",
        "/internal/v1/version",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(int_ver.status, 200, "body={}", int_ver.body);
    assert!(int_ver.header("x-rvisor-binary-version").is_some());
    assert!(int_ver.body.contains(r#""binary_version":"#));
    assert!(int_ver.body.contains(r#""binary_version_tag":"#));

    // 2. JSON create with ?wait=false, Idempotency-Key header, spot/stop
    let idem_key = "0102030405060708090a0b0c0d0e0f10";
    let spec = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let create_json = r#"{"tier":"spot","preemption_outcome":"stop","vcpus":2,"ram_mib":1024,"image":"alpine:3.20","wait":false}"#;
    let r1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes?wait=false",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
            ("Idempotency-Key", idem_key),
        ],
        create_json,
    );
    assert_eq!(r1.status, 201, "body={}", r1.body);
    assert_eq!(r1.header("content-type"), Some("application/json"));
    assert_eq!(
        r1.body.trim(),
        r#"{"job_id":"job-0000000000000001","preemption_outcome":"stop","runtime":"warden","state":"pending","tier":"spot"}"#
    );

    // Idempotent retry returns 200 with exact same JSON body
    let r2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes?wait=false",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", idem_key),
        ],
        create_json,
    );
    assert_eq!(r2.status, 200, "body={}", r2.body);
    assert_eq!(r1.body, r2.body);

    // Removed/unsupported create fields (request_id, spec_digest on rvisor, shape_class, argv) -> 400
    for rejected_body in [
        format!(r#"{{"request_id":"{idem_key}"}}"#),
        format!(r#"{{"spec_digest":"{spec}"}}"#),
        r#"{"shape_class":7}"#.to_owned(),
        r#"{"argv":["/bin/true"]}"#.to_owned(),
    ] {
        let rej = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[("Content-Type", "application/json")],
            &rejected_body,
        );
        assert_eq!(rej.status, 400, "body={rejected_body} resp={}", rej.body);
    }

    // Invalid Idempotency-Key (empty / whitespace) -> 400 invalid_idempotency_key
    let bad_idem = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "bad key with spaces"),
        ],
        "{}",
    );
    assert_eq!(bad_idem.status, 400, "body={}", bad_idem.body);
    assert!(bad_idem.body.contains("invalid_idempotency_key"));

    // Omitted request_id auto-generates unique RequestId and assigns 0:2
    let r_auto = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(r_auto.status, 201, "body={}", r_auto.body);
    assert!(r_auto.body.contains(r#""job_id":"job-0000000000000002""#));

    // 3. wait_ready=true blocks until placement + report_ready fire
    let bg_log = shared_log.clone();
    let placer = thread::spawn(move || {
        let target = JobId::new(0, 3);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if bg_log.query_job(target).found {
                let placement = PlacementRecord::assigned(
                    target,
                    7,
                    Attempt(1),
                    PlacementEpoch(1),
                    0,
                    0,
                    1_000,
                );
                bg_log
                    .append_placement(LeaderTerm(3), placement)
                    .expect("append placement");
                bg_log.report_ready(ReadyReport {
                    job_id: target,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    ready: true,
                    control_endpoint: "unix:///run/rvisor/0-3.sock".into(),
                    error_code: 0,
                    error_message: String::new(),
                });
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("job 0:3 never appeared in log");
    });

    let r_wait = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[("Content-Type", "application/json")],
        r#"{"wait":true,"wait_timeout_ms":5000}"#,
    );
    placer.join().unwrap();
    assert_eq!(r_wait.status, 201, "body={}", r_wait.body);
    assert!(r_wait.body.contains(r#""job_id":"job-0000000000000003""#));
    assert!(r_wait.body.contains(r#""state":"running""#));
    assert!(!r_wait.body.contains("worker_id"), "body={}", r_wait.body);
    assert!(!r_wait.body.contains("attempt"), "body={}", r_wait.body);
    assert!(!r_wait.body.contains("epoch"), "body={}", r_wait.body);
    assert!(
        !r_wait.body.contains("control_endpoint"),
        "body={}",
        r_wait.body
    );

    // 4. wait_ready=true reports spawn failure cleanly (502)
    let bg_fail_log = shared_log.clone();
    let failer = thread::spawn(move || {
        let target = JobId::new(0, 4);
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            if bg_fail_log.query_job(target).found {
                let placement = PlacementRecord::assigned(
                    target,
                    7,
                    Attempt(1),
                    PlacementEpoch(1),
                    0,
                    0,
                    1_000,
                );
                bg_fail_log
                    .append_placement(LeaderTerm(3), placement)
                    .expect("append placement");
                bg_fail_log.report_ready(ReadyReport {
                    job_id: target,
                    attempt: Attempt(1),
                    epoch: PlacementEpoch(1),
                    ready: false,
                    control_endpoint: String::new(),
                    error_code: 42,
                    error_message: "image digest missing".into(),
                });
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        panic!("job 0:4 never appeared in log");
    });

    let r_fail = http_send(
        addr,
        "POST",
        "/v1/sandboxes?wait=true",
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        r#"{"wait_timeout_ms":5000}"#,
    );
    failer.join().unwrap();
    assert_eq!(r_fail.status, 502, "body={}", r_fail.body);
    assert!(r_fail.body.contains(r#""error":"spawn_failed""#));
    assert!(r_fail.body.contains(r#""code":42"#));
    assert!(r_fail.body.contains("image digest missing"));

    // 5. Explicit POST /v1/sandboxes/<id>/resume:
    //    Legacy mode/job_id/manifest_digest on POST /v1/sandboxes are rejected with 400.
    for legacy in [
        r#"{"mode":"resume","job_id":"job-0000000000000003"}"#,
        r#"{"job_id":"job-0000000000000003"}"#,
        r#"{"mode":"create"}"#,
    ] {
        let rej = http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[("Content-Type", "application/json")],
            legacy,
        );
        assert_eq!(rej.status, 400, "legacy={legacy} body={}", rej.body);
    }

    // 409 on live job, 404 on unknown, 400 on old job_id form
    let resume_live = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000003/resume",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(resume_live.status, 409, "body={}", resume_live.body);

    let resume_missing = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-00000000000000z7/resume",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(resume_missing.status, 404, "body={}", resume_missing.body);

    let resume_old_form = http_send(
        addr,
        "POST",
        "/v1/sandboxes/0:3/resume",
        &[("Content-Type", "application/json")],
        "{}",
    );
    assert_eq!(resume_old_form.status, 400, "body={}", resume_old_form.body);
    assert!(
        resume_old_form.body.contains("invalid job_id"),
        "body={}",
        resume_old_form.body
    );

    // A stop: the only exit a resume comes back from.
    shared_log
        .record_manifest_owner(JobId::new(0, 3), [0xA1; 32], 1)
        .expect("record a manifest the tenant owns");
    shared_log
        .append_exit(
            LeaderTerm(3),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id: JobId::new(0, 3),
                reason: ExitReason::Moved,
                worker_id: 7,
                epoch: PlacementEpoch(1),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_000_000,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append exit");

    // GET /v1/sandboxes/<id> exposes state=stopped and last_snapshot_id (snap-*), no manifest_digest.
    let stopped_view = http_send(addr, "GET", "/v1/sandboxes/job-0000000000000003", &[], "");
    assert_eq!(stopped_view.status, 200, "body={}", stopped_view.body);
    assert!(stopped_view.body.contains(r#""state":"stopped""#));
    assert!(stopped_view.body.contains(r#""last_snapshot_id":"snap-"#));
    assert!(!stopped_view.body.contains("manifest_digest"));

    let resume_idem = "resume-job-3-key";
    let r_res1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000003/resume",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", resume_idem),
        ],
        "{}",
    );
    assert_eq!(r_res1.status, 201, "body={}", r_res1.body);
    assert!(r_res1.body.contains(r#""job_id":"job-0000000000000003""#));
    assert!(r_res1.body.contains(r#""state":"pending""#));

    let r_res2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000003/resume",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", resume_idem),
        ],
        "{}",
    );
    assert_eq!(r_res2.status, 200, "body={}", r_res2.body);
    assert_eq!(r_res1.body, r_res2.body);
}

#[test]
fn direct_terminate_routing_exit_status_and_list_endpoints() {
    let tmp = temp_dir("rvisor-api-terminate");
    let shard = ShardLog::open(tmp.path(), 0, LeaderTerm(5)).expect("open shard log");
    let shared_log = SharedShardLog::new(shard);
    let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log server");

    let worker = MockWorker::start(TerminateStatus::Delivered);
    shared_log.register_worker(WorkerSummary {
        worker_id: 42,
        identity: "worker-42".into(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::Arm64,
        lease_term: LeaseTerm(11),
        total_cpu_millis: 8000,
        free_cpu_millis: 6000,
        total_memory_mib: 16384,
        free_memory_mib: 12288,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    });

    let api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::RemoteLog(log_server.local_addr()),
    ))
    .expect("start api");
    let addr = api.local_addr();

    // Create sandbox 0:1 (JSON-only with Idempotency-Key)
    let c = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Content-Type", "application/json"),
            ("Idempotency-Key", "101112131415161718191a1b1c1d1e1f"),
        ],
        "{}",
    );
    assert_eq!(c.status, 201, "body={}", c.body);
    assert!(c.body.contains(r#""job_id":"job-0000000000000001""#));

    let job_id = JobId::new(0, 1);
    shared_log
        .append_placement(
            LeaderTerm(5),
            PlacementRecord::assigned(job_id, 42, Attempt(1), PlacementEpoch(2), 0, 0, 1_000),
        )
        .expect("append placement");
    shared_log.report_ready(ReadyReport {
        job_id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(2),
        ready: true,
        control_endpoint: "unix:///run/rvisor/0-1.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });

    // Unknown job terminate -> 404
    let missing = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-00000000000009rf/terminate",
        &[("Accept", "application/json")],
        "{}",
    );
    assert_eq!(missing.status, 404);

    // Direct terminate delivery -> 200 and verify exact wire fields on mock worker!
    let term = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[("Content-Type", "application/json")],
        r#"{"grace_ms":2500}"#,
    );
    assert_eq!(term.status, 200, "body={}", term.body);
    assert_eq!(
        term.body.trim(),
        r#"{"job_id":"job-0000000000000001","status":"delivered"}"#
    );

    let reqs = worker.take_received();
    assert_eq!(reqs.len(), 1);
    assert_eq!(
        reqs[0],
        TerminateRequest {
            leader_term: LeaderTerm(5),
            lease_term: LeaseTerm(11),
            job_id,
            epoch: PlacementEpoch(2),
            grace_ms: 2500,
        }
    );

    // Worker reports StaleTerm -> 409 Conflict
    worker.set_status(TerminateStatus::StaleTerm);
    let stale = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[("Accept", "application/json")],
        "{}",
    );
    assert_eq!(stale.status, 409, "body={}", stale.body);
    assert!(stale.body.contains(r#""error":"stale_term""#));
    let _ = worker.take_received();

    // Commit terminal ExitRecord(exit_code=0) in log
    shared_log
        .append_exit(
            LeaderTerm(5),
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 42,
                epoch: PlacementEpoch(2),
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1_700_000_123_456,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .expect("append exit");

    // Terminating already-exited job -> 200 already_exited without dialing worker again
    let term_again = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[("Accept", "application/json")],
        "{}",
    );
    assert_eq!(term_again.status, 200, "body={}", term_again.body);
    assert_eq!(
        term_again.body.trim(),
        r#"{"job_id":"job-0000000000000001","status":"already_exited"}"#
    );
    assert!(worker.take_received().is_empty());

    // DELETE /v1/sandboxes/job-0000000000000001 returns uniform 200 JSON envelope
    let del_resp = http_send(
        addr,
        "DELETE",
        "/v1/sandboxes/job-0000000000000001",
        &[],
        "",
    );
    assert_eq!(del_resp.status, 200, "body={}", del_resp.body);
    assert_eq!(
        del_resp.body.trim(),
        r#"{"deleted":true,"id":"job-0000000000000001"}"#
    );

    // GET /v1/sandboxes/job-0000000000000001 always returns JSON (even without Accept) and omits worker_id
    let get_no_accept = http_send(addr, "GET", "/v1/sandboxes/job-0000000000000001", &[], "");
    assert_eq!(get_no_accept.status, 200, "body={}", get_no_accept.body);
    assert_eq!(
        get_no_accept.header("content-type"),
        Some("application/json")
    );
    assert!(
        get_no_accept
            .body
            .contains(r#""job_id":"job-0000000000000001""#)
    );
    assert!(get_no_accept.body.contains(r#""state":"exited""#));
    assert!(!get_no_accept.body.contains("worker_id"));
    assert!(get_no_accept.body.contains(
        r#""exit":{"exit_code":0,"exit_count":1,"exited_at_unix_ms":1700000123456,"reason":"exited"}"#
    ));

    // GET /v1/sandboxes/job-0000000000000001 JSON (rvisor-sdk SandboxInfo contract)
    let get_json = http_send(
        addr,
        "GET",
        "/v1/sandboxes/job-0000000000000001",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(get_json.status, 200, "body={}", get_json.body);
    assert_eq!(get_json.body, get_no_accept.body);

    // The old `<shard>:<sequence>` form and other spellings of the same job are refused.
    for old_form in ["0:1", "JOB-0000000000000001", "job-1"] {
        let refused = http_send(
            addr,
            "GET",
            &format!("/v1/sandboxes/{old_form}"),
            &[("Accept", "application/json")],
            "",
        );
        assert_eq!(refused.status, 400, "{old_form}: body={}", refused.body);
        assert!(
            refused.body.contains("invalid_job_id"),
            "{old_form}: body={}",
            refused.body
        );
    }

    // GET /v1/sandboxes (always JSON, includes summary, omits worker_id)
    let list_json = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(list_json.status, 200, "body={}", list_json.body);
    assert!(list_json.body.starts_with(r#"{"sandboxes":[{"#));
    assert!(
        list_json
            .body
            .contains(r#""job_id":"job-0000000000000001""#)
    );
    assert!(
        !list_json.body.contains("worker_id"),
        "public list must omit worker_id: {}",
        list_json.body
    );
    assert!(
        list_json.body.contains(
            r#""summary":{"exited":1,"pending":0,"placed":0,"running":0,"stopped":0,"total":1}"#
        ),
        "body={}",
        list_json.body
    );

    let list_no_accept = http_send(addr, "GET", "/v1/sandboxes", &[], "");
    assert_eq!(list_no_accept.status, 200);
    assert_eq!(
        list_no_accept.header("content-type"),
        Some("application/json")
    );
    assert_eq!(list_no_accept.body, list_json.body);

    // GET /v1/workers is removed from public listener (404); served on internal_addr() at /internal/v1/workers.
    let pub_workers = http_send(addr, "GET", "/v1/workers", &[], "");
    assert_eq!(pub_workers.status, 404, "body={}", pub_workers.body);

    let workers_json = http_send(
        api.internal_addr(),
        "GET",
        "/internal/v1/workers",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(workers_json.status, 200, "body={}", workers_json.body);
    assert!(workers_json.header("x-rvisor-binary-version").is_some());
    for expected in [
        r#""workers":["#,
        r#""worker_id":"worker-000000000001a""#,
        r#""state":"ready""#,
        &format!(r#""endpoint":"{}""#, worker.addr),
        r#""arch":"arm64""#,
        r#""reclaimable":false"#,
        r#""draining":false"#,
        r#""cpu_millis_total":8000"#,
        r#""cpu_millis_available":6000"#,
        r#""memory_mib_total":16384"#,
        r#""memory_mib_available":12288"#,
        r#""active_jobs":1"#,
        r#""lease_term":11"#,
        r#""identity":"worker-42""#,
    ] {
        assert!(
            workers_json.body.contains(expected),
            "missing {expected} in {}",
            workers_json.body
        );
    }
}

#[test]
fn terminate_waits_for_pending_placement_and_handles_unplaced_timeout() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let worker = MockWorker::start(TerminateStatus::Delivered);
    shared_log.register_worker(WorkerSummary {
        worker_id: 9,
        identity: "worker-9".into(),
        spiffe_uri: String::new(),
        listen_addr: worker.addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::X86_64,
        lease_term: LeaseTerm(2),
        total_cpu_millis: 4000,
        free_cpu_millis: 4000,
        total_memory_mib: 8192,
        free_memory_mib: 8192,
        reclaimable: true,
        draining: false,
        active_jobs: 0,
    });

    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log.clone()),
        )
        .with_terminate_wait_timeout(Duration::from_millis(600)),
    )
    .expect("start api");
    let addr = api.local_addr();

    // Job 0:1 created, then placed 40ms later while terminate is already in flight
    let c1 = http_send(addr, "POST", "/v1/sandboxes", &[], "");
    assert_eq!(c1.status, 201);

    let bg_log = shared_log.clone();
    let placer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(40));
        let id = JobId::new(0, 1);
        bg_log
            .append_placement(
                LeaderTerm(1),
                PlacementRecord::assigned(id, 9, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
            )
            .expect("append placement");
        bg_log.report_ready(ReadyReport {
            job_id: id,
            attempt: Attempt(1),
            epoch: PlacementEpoch(1),
            ready: true,
            control_endpoint: "unix:///run/0-1.sock".into(),
            error_code: 0,
            error_message: String::new(),
        });
    });

    let t1 = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[],
        "",
    );
    placer.join().unwrap();
    assert_eq!(t1.status, 200, "body={}", t1.body);
    assert!(t1.body.contains(r#""status":"delivered""#));
    assert_eq!(worker.take_received().len(), 1);

    // Job 0:2 never placed -> 409 job_not_placed after terminate_wait_timeout
    let c2 = http_send(addr, "POST", "/v1/sandboxes", &[], "");
    assert_eq!(c2.status, 201);
    let t2 = http_send(
        addr,
        "POST",
        "/v1/sandboxes/job-0000000000000002/terminate",
        &[("Accept", "application/json")],
        "{}",
    );
    assert_eq!(t2.status, 409, "body={}", t2.body);
    assert!(t2.body.contains(r#""error":"job_not_placed""#));
}

#[test]
fn fork_and_exec_refuse_bad_requests() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    ))
    .expect("start api");
    let addr = api.local_addr();

    {
        let path = "/v1/sandboxes/job-0000000000000001/fork";
        let resp_json = http_send(
            addr,
            "POST",
            path,
            &[("Content-Type", "application/json")],
            "{}",
        );
        assert_eq!(resp_json.status, 404, "path={path} body={}", resp_json.body);
        assert!(resp_json.body.contains(r#""error":"not_found""#));

        let resp_txt = http_send(addr, "POST", path, &[], "");
        assert_eq!(resp_txt.status, 404, "path={path} body={}", resp_txt.body);
        assert!(resp_txt.body.contains(r#""error":"not_found""#));

        let wrong_method = http_send(addr, "GET", path, &[], "");
        assert_eq!(wrong_method.status, 405);
    }

    let path = "/v1/sandboxes/job-0000000000000001/exec";
    let json = [("Content-Type", "application/json")];
    assert_eq!(http_send(addr, "GET", path, &[], "").status, 405);
    let over_timeout = format!(
        r#"{{"command":["/bin/true"],"timeout_ms":{}}}"#,
        rvisor_protocol::MAX_EXEC_TIMEOUT_MS + 1
    );
    for body in [
        "{}",
        r#"{"command":[]}"#,
        r#"{"cmd":["/bin/true"]}"#,
        r#"{"argv":["/bin/true"]}"#,
        r#"{"command":["/bin/true"],"timeout_ms":0}"#,
        over_timeout.as_str(),
        r#"{"command":["/bin/true"],"timeout_ms":"100"}"#,
        r#"{"command":["/bin/true"],"timeout_ms":1.5}"#,
        r#"{"command":["/bin/true"],"timeout_ms":-5}"#,
        r#"{"command":["/bin/true"],"env":{"BAD=KEY":"x"}}"#,
    ] {
        let resp = http_send(addr, "POST", path, &json, body);
        assert_eq!(resp.status, 400, "body={body} resp={}", resp.body);
        if body.contains("timeout_ms") {
            assert!(resp.body.contains("timeout_ms"), "{}", resp.body);
            assert!(
                resp.body
                    .contains(&rvisor_protocol::MAX_EXEC_TIMEOUT_MS.to_string()),
                "{}",
                resp.body
            );
        }
    }
    // `command` errors name `command` (not `argv`) and allow up to 4096 entries (above parse_argv's 256).
    let bad_cmd = http_send(addr, "POST", path, &json, r#"{"command":"not-an-array"}"#);
    assert_eq!(bad_cmd.status, 400);
    assert!(bad_cmd.body.contains("`command`"), "{}", bad_cmd.body);
    assert!(!bad_cmd.body.contains("`argv`"), "{}", bad_cmd.body);

    let many_args = format!(
        r#"{{"command":[{}]}}"#,
        (0..300).map(|_| "\"a\"").collect::<Vec<_>>().join(",")
    );
    // Passes validation (reaches 404 sandbox not found instead of 400 >256 entries).
    assert_eq!(http_send(addr, "POST", path, &json, &many_args).status, 404);

    let too_many_args = format!(
        r#"{{"command":[{}]}}"#,
        (0..=rvisor_protocol::MAX_EXEC_ENTRIES)
            .map(|_| "\"a\"")
            .collect::<Vec<_>>()
            .join(",")
    );
    let over = http_send(addr, "POST", path, &json, &too_many_args);
    assert_eq!(over.status, 400, "{}", over.body);
    assert!(over.body.contains("`command`"), "{}", over.body);

    assert_eq!(
        http_send(addr, "POST", path, &json, r#"{"command":["/bin/true"]}"#).status,
        404
    );
}

#[test]
fn bearer_auth_and_cli_env_and_explicit_log_503() {
    // 1. In-process ApiServer with api_key
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("top-secret-key".into())),
    )
    .expect("start api");
    let addr = api.local_addr();

    // /healthz remains unauthenticated
    assert_eq!(http_send(addr, "GET", "/healthz", &[], "").status, 200);

    // Missing / wrong / bad-scheme tokens rejected with 401
    assert_eq!(http_send(addr, "GET", "/v1/sandboxes", &[], "").status, 401);
    assert_eq!(
        http_send(
            addr,
            "POST",
            "/v1/sandboxes",
            &[("Authorization", "Bearer wrong-key")],
            "{}"
        )
        .status,
        401
    );
    assert_eq!(
        http_send(
            addr,
            "GET",
            "/v1/sandboxes",
            &[("Authorization", "Basic top-secret-key")],
            ""
        )
        .status,
        401
    );

    // Valid Bearer token accepted
    let ok = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer top-secret-key"),
            ("Content-Type", "application/json"),
        ],
        "{}",
    );
    assert_eq!(ok.status, 201, "body={}", ok.body);

    // 2. CLI binary honors RVISOR_API_KEY and --log (returns 503 when remote log is unreachable)
    let tmp = temp_dir("rvisor-api-cli-env");
    let addr_file = tmp.path().join("api.addr");
    // Bind and immediately drop a TCP listener to obtain an unused ephemeral port.
    let dead_log_addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };

    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--log")
            .arg(dead_log_addr.to_string())
            .arg("--addr-file")
            .arg(&addr_file)
            .env("RVISOR_API_KEY", "env-secret-99"),
    );

    let bin_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    assert_eq!(http_send(bin_addr, "GET", "/healthz", &[], "").status, 200);
    assert_eq!(
        http_send(bin_addr, "GET", "/v1/sandboxes", &[], "").status,
        401
    );
    let unavail = http_send(
        bin_addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer env-secret-99"),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(unavail.status, 503, "body={}", unavail.body);
    assert!(unavail.body.contains(r#""error":"service_unavailable""#));
}

#[test]
fn http_keep_alive_pipelining_chunked_limits_and_clean_shutdown() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let mut api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    ))
    .expect("start api");
    let addr = api.local_addr();

    // 1. Sequential keep-alive requests on one TCP connection
    {
        let stream = TcpStream::connect(addr).expect("connect keep-alive");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream);

        for i in 1..=4u64 {
            let body = format!(r#"{{"tenant_id":{i}}}"#);
            let req = format!(
                "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{body}",
                body.len()
            );
            reader.get_mut().write_all(req.as_bytes()).unwrap();
            let resp = read_one_http_response(&mut reader);
            assert_eq!(resp.status, 201);
            assert_eq!(resp.header("connection"), Some("keep-alive"));
            assert!(
                resp.body
                    .contains(&format!(r#""job_id":"{}""#, JobId::new(0, i)))
            );
        }

        // 2. Pipelined requests written in a single TCP write
        let pipelined = format!(
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\n\r\n\
             GET /v1/sandboxes/job-0000000000000002 HTTP/1.1\r\nHost: {addr}\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
        );
        reader.get_mut().write_all(pipelined.as_bytes()).unwrap();

        let p1 = read_one_http_response(&mut reader);
        assert_eq!(p1.status, 200);
        assert_eq!(p1.body.trim(), r#"{"status":"ok"}"#);

        let p2 = read_one_http_response(&mut reader);
        assert_eq!(p2.status, 200);
        assert_eq!(p2.header("connection"), Some("close"));
        assert!(p2.body.contains(r#""job_id":"job-0000000000000002""#));
    }

    // 3. Chunked Transfer-Encoding request body
    {
        let mut stream = TcpStream::connect(addr).expect("connect chunked");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let chunked = format!(
            "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
             8\r\n{{\"tier\":\r\n\
             7\r\n\"spot\"}}\r\n\
             0\r\n\r\n"
        );
        stream.write_all(chunked.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let resp = read_one_http_response(&mut reader);
        assert_eq!(resp.status, 201, "body={}", resp.body);
        assert!(resp.body.contains(r#""tier":"spot""#));
    }

    // 4. Oversized Content-Length -> 413 Payload Too Large
    {
        let mut stream = TcpStream::connect(addr).expect("connect 413");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let req = format!(
            "POST /v1/sandboxes HTTP/1.1\r\nHost: {addr}\r\nContent-Length: 50000000\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let resp = read_one_http_response(&mut reader);
        assert_eq!(resp.status, 413);
    }

    // 5. Oversized header line -> 431 Request Header Fields Too Large
    {
        let mut stream = TcpStream::connect(addr).expect("connect 431");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let huge = "x".repeat(20_000);
        let req = format!(
            "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nX-Huge: {huge}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).unwrap();
        let mut reader = BufReader::new(stream);
        let resp = read_one_http_response(&mut reader);
        assert_eq!(resp.status, 431);
    }

    // 6. Malformed request line -> 400 Bad Request
    {
        let mut stream = TcpStream::connect(addr).expect("connect 400");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        stream.write_all(b"GARBAGE\r\n\r\n").unwrap();
        let mut reader = BufReader::new(stream);
        let resp = read_one_http_response(&mut reader);
        assert_eq!(resp.status, 400);
    }

    // 7. Clean shutdown while an idle keep-alive socket is still open
    let _idle_socket = TcpStream::connect(addr).expect("open idle keep-alive socket");
    thread::sleep(Duration::from_millis(20));
    let start = Instant::now();
    api.shutdown();
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "shutdown hung on idle keep-alive socket ({:?})",
        start.elapsed()
    );
}

#[test]
fn cli_scheduler_probe_connects_to_live_rvsc_and_pool_handles_concurrent_wait_ready() {
    let tmp = temp_dir("rvisor-api-sched-probe");
    let log_dir = tmp.path().join("log-state");
    let api_dir = tmp.path().join("api-state");
    let addr_file = tmp.path().join("api.addr");
    fs::create_dir_all(&log_dir).unwrap();
    fs::create_dir_all(&api_dir).unwrap();

    let shard = ShardLog::open(&log_dir, 0, LeaderTerm(2)).expect("open shard log");
    let shared_log = SharedShardLog::new(shard);
    let log_server = LogServer::bind("127.0.0.1:0", shared_log.clone()).expect("bind log server");

    // Pass BOTH --scheduler (live RVSC server) and --state-dir, matching acceptance_i1 / local stack.
    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--scheduler")
            .arg(log_server.local_addr().to_string())
            .arg("--state-dir")
            .arg(&api_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );
    let api_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));

    // Start a long-poll wait_ready on one thread while another thread issues a fast GET /v1/sandboxes,
    // verifying RemoteLogPool uses multiple connections and does not serialize behind the long-poll.
    let slow_waiter = thread::spawn(move || {
        http_send(
            api_addr,
            "POST",
            "/v1/sandboxes",
            &[("Content-Type", "application/json")],
            r#"{"wait":true,"wait_timeout_ms":1500}"#,
        )
    });

    // Wait until the slow request has committed job 0:1 into the remote LogServer (proving probe chose remote!).
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if shared_log.query_job(JobId::new(0, 1)).found {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        shared_log.query_job(JobId::new(0, 1)).found,
        "CLI --scheduler probe should have routed creates to the live remote LogServer"
    );

    // Concurrent fast query must return well before the 1500ms wait_ready timeout!
    let fast_start = Instant::now();
    let fast_resp = http_send(
        api_addr,
        "GET",
        "/v1/sandboxes/job-0000000000000001",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(fast_resp.status, 200);
    assert!(
        fast_start.elapsed() < Duration::from_millis(500),
        "concurrent GET blocked behind wait_ready ({:?})",
        fast_start.elapsed()
    );

    // Wake the slow waiter cleanly by placing and marking 0:1 ready.
    let id = JobId::new(0, 1);
    shared_log
        .append_placement(
            LeaderTerm(2),
            PlacementRecord::assigned(id, 55, Attempt(1), PlacementEpoch(1), 0, 0, 1_000),
        )
        .unwrap();
    shared_log.report_ready(ReadyReport {
        job_id: id,
        attempt: Attempt(1),
        epoch: PlacementEpoch(1),
        ready: true,
        control_endpoint: "unix:///run/0-1.sock".into(),
        error_code: 0,
        error_message: String::new(),
    });

    let slow_resp = slow_waiter.join().unwrap();
    assert_eq!(slow_resp.status, 201, "body={}", slow_resp.body);
    assert!(slow_resp.body.contains(r#""state":"running""#));

    // Also test unreachable worker returns 502 Bad Gateway on terminate.
    let dead_worker_addr = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    shared_log.register_worker(WorkerSummary {
        worker_id: 55,
        identity: "dead-worker".into(),
        spiffe_uri: String::new(),
        listen_addr: dead_worker_addr.to_string(),
        tunnel_addr: String::new(),
        arch: HostArch::Arm64,
        lease_term: LeaseTerm(1),
        total_cpu_millis: 2000,
        free_cpu_millis: 1000,
        total_memory_mib: 4096,
        free_memory_mib: 2048,
        reclaimable: false,
        draining: false,
        active_jobs: 1,
    });
    let term_unreach = http_send(
        api_addr,
        "POST",
        "/v1/sandboxes/job-0000000000000001/terminate",
        &[("Accept", "application/json")],
        "{}",
    );
    assert_eq!(term_unreach.status, 502, "body={}", term_unreach.body);
    assert!(
        term_unreach
            .body
            .contains(r#""error":"worker_unreachable""#)
    );
}

fn send_raw_bytes(addr: SocketAddr, bytes: &[u8], shutdown_write: bool) -> RawHttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect raw");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream.write_all(bytes).expect("write raw bytes");
    if shutdown_write {
        let _ = stream.shutdown(std::net::Shutdown::Write);
    }
    let mut reader = BufReader::new(stream);
    read_one_http_response(&mut reader)
}

#[test]
fn partial_stalled_request_does_not_hang_shutdown_and_slowloris_returns_408() {
    // 1. Stalled partial request `"G"` must not block `ApiServer::shutdown()`.
    {
        let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let mut api = ApiServer::start(ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        ))
        .expect("start api");
        let addr = api.local_addr();

        let mut stalled = TcpStream::connect(addr).expect("connect stalled");
        stalled.write_all(b"G").expect("send partial byte");
        thread::sleep(Duration::from_millis(25));

        let start = Instant::now();
        api.shutdown();
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "shutdown hung on stalled partial request ({:?})",
            start.elapsed()
        );
    }

    // 2. Slowloris byte-by-byte trickle exceeds overall `request_read_timeout` -> 408 Request Timeout.
    {
        let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
        let api = ApiServer::start(
            ApiConfig::new(
                "127.0.0.1:0".parse().unwrap(),
                ApiBackend::EmbeddedLog(shared_log),
            )
            .with_request_read_timeout(Duration::from_millis(200)),
        )
        .expect("start api");
        let addr = api.local_addr();

        let mut trickle = TcpStream::connect(addr).expect("connect slowloris");
        trickle
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        trickle.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
        // Drip 1 byte every 25ms (faster than the 50ms poll interval) past the 200ms deadline.
        for b in b"Host: example.com\r\nX-Slow: aaaaaaaaaaaaaaaa" {
            if trickle.write_all(&[*b]).is_err() {
                break;
            }
            thread::sleep(Duration::from_millis(25));
        }
        let mut reader = BufReader::new(trickle);
        let resp = read_one_http_response(&mut reader);
        assert_eq!(
            resp.status, 408,
            "expected 408 Request Timeout, got {}",
            resp.body
        );
    }
}

#[test]
fn strict_http11_framing_rejects_truncated_eof_chunked_smuggling_and_missing_host() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(ApiConfig::new(
        "127.0.0.1:0".parse().unwrap(),
        ApiBackend::EmbeddedLog(shared_log),
    ))
    .expect("start api");
    let addr = api.local_addr();

    // 1. Truncated `\r`+EOF in headers must NOT be treated as blank line terminator!
    let r = send_raw_bytes(addr, b"GET /healthz HTTP/1.1\r\nHost: x\r\n\r", true);
    assert_eq!(r.status, 400, "truncated header CR+EOF must be 400");

    // 2. Truncated `\r`+EOF in chunked trailer must NOT be accepted!
    let r = send_raw_bytes(
        addr,
        b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r",
        true,
    );
    assert_eq!(r.status, 400, "truncated chunk trailer CR+EOF must be 400");

    // 3. Bare `\n` on chunk size line, chunk payload terminator, or chunk trailer -> 400
    for (label, raw) in [
        (
            "bare LF chunk size",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2\n{}\r\n0\r\n\r\n"[..],
        ),
        (
            "bare LF after chunk payload",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\n0\r\n\r\n"[..],
        ),
        (
            "bare LF trailer terminator",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2\r\n{}\r\n0\r\n\n"[..],
        ),
        (
            "leading space in chunk size",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n 2\r\n{}\r\n0\r\n\r\n"[..],
        ),
        (
            "trailing tab in chunk size",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2\t\r\n{}\r\n0\r\n\r\n"[..],
        ),
        (
            "unicode NBSP in chunk size",
            "POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n\u{00A0}2\r\n{}\r\n0\r\n\r\n".as_bytes(),
        ),
        (
            "bare CR in chunk extension",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n2;a\rb\r\n{}\r\n0\r\n\r\n"[..],
        ),
        (
            "malformed chunk trailer line",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\nNotAValidHeader\r\n\r\n"[..],
        ),
        (
            "unicode NBSP in Content-Length",
            "POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nContent-Length: 2\u{00A0}\r\n\r\n{}".as_bytes(),
        ),
        (
            "empty leading comma in Transfer-Encoding",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: , chunked\r\n\r\n0\r\n\r\n"[..],
        ),
        (
            "empty trailing comma in Transfer-Encoding",
            &b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked,\r\n\r\n0\r\n\r\n"[..],
        ),
        (
            "Transfer-Encoding on HTTP/1.0",
            &b"POST /v1/sandboxes HTTP/1.0\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"[..],
        ),
        (
            "missing Host header on HTTP/1.1",
            &b"GET /healthz HTTP/1.1\r\nConnection: close\r\n\r\n"[..],
        ),
        (
            "duplicate Host headers on HTTP/1.1",
            &b"GET /healthz HTTP/1.1\r\nHost: a\r\nHost: b\r\nConnection: close\r\n\r\n"[..],
        ),
    ] {
        let resp = send_raw_bytes(addr, raw, false);
        assert_eq!(resp.status, 400, "case `{label}` expected 400, got {} ({})", resp.status, resp.body);
    }

    // 4. Oversized chunk trailers (> 64 KiB total) -> 431
    let mut big_trailer_req = Vec::new();
    big_trailer_req.extend_from_slice(
        b"POST /v1/sandboxes HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n",
    );
    let val = "a".repeat(2000);
    for i in 0..40 {
        big_trailer_req.extend_from_slice(format!("X-Trailer-{i}: {val}\r\n").as_bytes());
    }
    big_trailer_req.extend_from_slice(b"\r\n");
    let big_resp = send_raw_bytes(addr, &big_trailer_req, false);
    assert_eq!(big_resp.status, 431, "oversized trailers must return 431");

    // 5. HTTP/1.0 without Host succeeds, and Expect: 100-continue on HTTP/1.0 emits no 100 interim.
    let h10 = send_raw_bytes(
        addr,
        b"GET /healthz HTTP/1.0\r\nExpect: 100-continue\r\n\r\n",
        false,
    );
    assert_eq!(h10.status, 200);
    assert_eq!(h10.body, "ok\n");
}

#[test]
fn auth_www_authenticate_header_multiplicity_and_empty_cli_api_key_fallback() {
    let shared_log = SharedShardLog::new(ShardLog::in_memory(0, LeaderTerm(1)));
    let api = ApiServer::start(
        ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(shared_log),
        )
        .with_api_key(Some("secret-token".into())),
    )
    .expect("start api");
    let addr = api.local_addr();

    // 1. 401 includes `WWW-Authenticate: Bearer`
    let unauth = http_send(addr, "GET", "/v1/sandboxes", &[], "");
    assert_eq!(unauth.status, 401);
    assert_eq!(unauth.header("www-authenticate"), Some("Bearer"));

    // 2. Duplicate Authorization headers rejected with 401 + WWW-Authenticate: Bearer
    let dup_auth = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer secret-token"),
            ("Authorization", "Bearer secret-token"),
        ],
        "",
    );
    assert_eq!(dup_auth.status, 401);
    assert_eq!(dup_auth.header("www-authenticate"), Some("Bearer"));

    // 3. Conflicting duplicate Idempotency-Key headers -> 400
    let dup_idem = http_send(
        addr,
        "POST",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer secret-token"),
            ("Idempotency-Key", "0102030405060708090a0b0c0d0e0f10"),
            ("Idempotency-Key", "ffffffffffffffffffffffffffffffff"),
        ],
        "",
    );
    assert_eq!(dup_idem.status, 400);

    // 4. Multiple Accept headers negotiate JSON even when second Accept has application/json
    let multi_accept = http_send(
        addr,
        "GET",
        "/healthz",
        &[("Accept", "text/plain"), ("Accept", "application/json")],
        "",
    );
    assert_eq!(multi_accept.status, 200);
    assert_eq!(
        multi_accept.header("content-type"),
        Some("application/json")
    );
    assert_eq!(multi_accept.body.trim(), r#"{"status":"ok"}"#);

    // 5. CLI `--api-key ""` falls back to `RVISOR_API_KEY` env var
    let tmp = temp_dir("rvisor-api-empty-key-fallback");
    let state_dir = tmp.path().join("state");
    let addr_file = tmp.path().join("api.addr");
    fs::create_dir_all(&state_dir).unwrap();

    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .arg("--listen")
            .arg("127.0.0.1:0")
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file)
            .arg("--api-key")
            .arg("")
            .env("RVISOR_API_KEY", "env-fallback-key"),
    );

    let bin_addr = wait_for_addr_file(&addr_file, Duration::from_secs(3));
    let rejected = http_send(bin_addr, "GET", "/v1/sandboxes", &[], "");
    assert_eq!(rejected.status, 401);
    assert_eq!(rejected.header("www-authenticate"), Some("Bearer"));

    let accepted = http_send(
        bin_addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Authorization", "Bearer env-fallback-key"),
            ("Accept", "application/json"),
        ],
        "",
    );
    assert_eq!(accepted.status, 200);
}

/// Run the API binary expecting it to refuse to start: exit 2 within 10 s, stderr containing `needle`.
fn expect_startup_refusal(cmd: &mut Command, needle: &str) {
    let mut guard = ChildGuard::spawn(cmd.env_remove("RVISOR_API_KEY"));
    let deadline = Instant::now() + Duration::from_secs(10);
    let child = guard.0.as_mut().expect("child");
    let status = loop {
        if let Some(status) = child.try_wait().expect("try_wait") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "API started instead of refusing ({needle})"
        );
        thread::sleep(Duration::from_millis(10));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .expect("stderr")
        .read_to_string(&mut stderr)
        .expect("read stderr");
    assert_eq!(status.code(), Some(2), "stderr: {stderr}");
    assert!(stderr.contains(needle), "stderr: {stderr}");
}

#[test]
fn cli_refuses_non_loopback_listen_without_a_key() {
    let tmp = temp_dir("rvisor-api-open-refused");
    expect_startup_refusal(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .args(["--listen", "0.0.0.0:0", "--state-dir"])
            .arg(tmp.path()),
        "without an API key",
    );
}

#[test]
fn cli_api_key_file_guards_a_non_loopback_listener() {
    let tmp = temp_dir("rvisor-api-key-file");
    let key_file = tmp.path().join("api.key");
    let addr_file = tmp.path().join("api.addr");
    let state_dir = tmp.path().join("state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(&key_file, "file-key-123\n").unwrap();
    let _child = ChildGuard::spawn(
        Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"))
            .env_remove("RVISOR_API_KEY")
            .arg("--listen")
            .arg("0.0.0.0:0")
            .arg("--api-key-file")
            .arg(&key_file)
            .arg("--state-dir")
            .arg(&state_dir)
            .arg("--addr-file")
            .arg(&addr_file),
    );
    let bound = wait_for_addr_file(&addr_file, Duration::from_secs(5));
    let addr = SocketAddr::from(([127, 0, 0, 1], bound.port()));
    let denied = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[("Accept", "application/json")],
        "",
    );
    assert_eq!(denied.status, 401);
    let allowed = http_send(
        addr,
        "GET",
        "/v1/sandboxes",
        &[
            ("Accept", "application/json"),
            ("Authorization", "Bearer file-key-123"),
        ],
        "",
    );
    assert_eq!(allowed.status, 200);
}

#[test]
fn cli_guard_covers_rpc_listen_and_bad_key_files() {
    let tmp = temp_dir("rvisor-api-guard-cases");
    let api = || {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_rvisor-infra-api"));
        cmd.args(["--listen", "127.0.0.1:0", "--state-dir"])
            .arg(tmp.path());
        cmd
    };
    expect_startup_refusal(
        api().args(["--rpc-listen", "0.0.0.0:0"]),
        "without an API key",
    );

    let empty = tmp.path().join("empty.key");
    fs::write(&empty, "\n").unwrap();
    expect_startup_refusal(api().arg("--api-key-file").arg(&empty), "one key");

    let two = tmp.path().join("two.key");
    fs::write(&two, "a b\n").unwrap();
    expect_startup_refusal(api().arg("--api-key-file").arg(&two), "one key");

    let good = tmp.path().join("good.key");
    fs::write(&good, "good-key\n").unwrap();
    expect_startup_refusal(
        api().args(["--api-key", "k", "--api-key-file"]).arg(&good),
        "only one of",
    );
}
