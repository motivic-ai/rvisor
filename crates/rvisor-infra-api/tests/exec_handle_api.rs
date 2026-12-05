#![forbid(unsafe_code)]

//! End-to-end HTTP integration tests for Wave 2B unified `ExecHandle` routes
//! (`/v1/sandboxes/<id>/exec/*`) against a live `ApiServer` and a mock worker
//! speaking `WorkerMessage::ExecHandleRequest` / `ExecHandleResponse` / `ExecStreamEvent`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm, PROTOCOL_VERSION, PlacementEpoch,
    PlacementRecord, RuntimeExecOutputSlice, RuntimeExecResult, RuntimeExecState,
    RuntimeExecStatus, RuntimeExecStreamEvent, RuntimeExecStreamKind, WorkerExecHandleOp,
    WorkerExecHandleResponse, WorkerExecHandleResult, WorkerExecResponse, WorkerMessage,
};
use tempfile::TempDir;

const LEADER: LeaderTerm = LeaderTerm(5);
const LEASE: LeaseTerm = LeaseTerm(11);
const EPOCH: PlacementEpoch = PlacementEpoch(2);
const WAIT: Duration = Duration::from_secs(10);

struct MockWorker {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    quiet_disconnected: Arc<AtomicBool>,
    last_start_stdin: Arc<Mutex<Option<Vec<u8>>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockWorker {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock worker");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop);
        let quiet_disconnected = Arc::new(AtomicBool::new(false));
        let quiet_c = Arc::clone(&quiet_disconnected);
        let last_start_stdin = Arc::new(Mutex::new(None));
        let stdin_c = Arc::clone(&last_start_stdin);

        let handle = thread::spawn(move || {
            let mut peers = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let stop_peer = Arc::clone(&stop_c);
                        let quiet_peer = Arc::clone(&quiet_c);
                        let stdin_peer = Arc::clone(&stdin_c);
                        peers.push(thread::spawn(move || {
                            serve_peer(stream, &stop_peer, &quiet_peer, &stdin_peer)
                        }));
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
            for p in peers {
                let _ = p.join();
            }
        });

        Self {
            addr,
            stop,
            quiet_disconnected,
            last_start_stdin,
            handle: Some(handle),
        }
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

fn read_worker_frame(stream: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).ok()?;
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    stream.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).ok()?;
    Some((h.correlation_id, msg))
}

fn write_worker_frame(stream: &mut TcpStream, corr: u64, msg: &WorkerMessage) -> bool {
    let frame = msg
        .encode_frame_with_version(PROTOCOL_VERSION, corr)
        .expect("encode worker frame");
    stream.write_all(&frame).is_ok() && stream.flush().is_ok()
}

fn serve_peer(
    mut stream: TcpStream,
    stop: &AtomicBool,
    quiet_disconnected: &AtomicBool,
    last_start_stdin: &Mutex<Option<Vec<u8>>>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + WAIT;
    let frame = loop {
        let mut probe = [0u8; 1];
        match stream.peek(&mut probe) {
            Ok(0) => return,
            Ok(_) => {
                let _ = stream.set_read_timeout(Some(WAIT));
                break read_worker_frame(&mut stream);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                if stop.load(Ordering::Acquire) || Instant::now() > deadline {
                    return;
                }
            }
            Err(_) => return,
        }
    };
    let Some((corr, msg)) = frame else {
        return;
    };

    match msg {
        WorkerMessage::ExecRequest(req) => {
            let reply = WorkerMessage::ExecResponse(WorkerExecResponse {
                job_id: req.job_id,
                result: RuntimeExecResult::Exited {
                    exit_code: 0,
                    stdout: format!("sync:{}", req.exec.argv.join(" ")).into_bytes(),
                    stderr: Vec::new(),
                },
            });
            let _ = write_worker_frame(&mut stream, corr, &reply);
        }
        WorkerMessage::ExecHandleRequest(req) => {
            assert_eq!(req.epoch, EPOCH);
            match req.op {
                WorkerExecHandleOp::Start(start) => {
                    *last_start_stdin.lock().unwrap() = start.stdin;
                    let reply = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: WorkerExecHandleResult::Started {
                            exec_id: 101,
                            pid: 9001,
                        },
                    });
                    let _ = write_worker_frame(&mut stream, corr, &reply);
                }
                WorkerExecHandleOp::Poll { exec_id } => {
                    let result = if exec_id == 999 {
                        WorkerExecHandleResult::Error {
                            code: -2,
                            message: "exec handle not found".into(),
                        }
                    } else {
                        WorkerExecHandleResult::Status(RuntimeExecStatus {
                            exec_id,
                            state: RuntimeExecState::Running { pid: 9001 },
                            stdout_bytes: 11,
                            stderr_bytes: 4,
                            stdout_dropped_bytes: 0,
                            stderr_dropped_bytes: 0,
                        })
                    };
                    let reply = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result,
                    });
                    let _ = write_worker_frame(&mut stream, corr, &reply);
                }
                WorkerExecHandleOp::Output {
                    exec_id,
                    stdout_offset,
                    stderr_offset,
                    ..
                } => {
                    let (stdout, stdout_next) = if stdout_offset == 0 {
                        (b"hello ".to_vec(), 6)
                    } else {
                        (b"world".to_vec(), stdout_offset + 5)
                    };
                    let (stderr, stderr_next) = if stderr_offset == 0 {
                        (b"warn".to_vec(), 4)
                    } else {
                        (Vec::new(), stderr_offset)
                    };
                    let reply = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: WorkerExecHandleResult::Output(RuntimeExecOutputSlice {
                            exec_id,
                            stdout,
                            stdout_offset,
                            stdout_next_offset: stdout_next,
                            stderr,
                            stderr_offset,
                            stderr_next_offset: stderr_next,
                            done: stdout_offset > 0,
                        }),
                    });
                    let _ = write_worker_frame(&mut stream, corr, &reply);
                }
                WorkerExecHandleOp::Kill { .. } => {
                    let reply = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: WorkerExecHandleResult::KillAck,
                    });
                    let _ = write_worker_frame(&mut stream, corr, &reply);
                }
                WorkerExecHandleOp::Subscribe { exec_id: 202, .. } => {
                    let ack = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: WorkerExecHandleResult::Subscribed,
                    });
                    if !write_worker_frame(&mut stream, corr, &ack) {
                        return;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_millis(50)));
                    let mut buf = [0u8; 1];
                    while !stop.load(Ordering::Acquire) {
                        match stream.read(&mut buf) {
                            Ok(0) => {
                                quiet_disconnected.store(true, Ordering::Release);
                                return;
                            }
                            Ok(_) => continue,
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::TimedOut
                                        | ErrorKind::WouldBlock
                                        | ErrorKind::Interrupted
                                ) => {}
                            Err(_) => {
                                quiet_disconnected.store(true, Ordering::Release);
                                return;
                            }
                        }
                    }
                }
                WorkerExecHandleOp::Subscribe { exec_id, .. } => {
                    let ack = WorkerMessage::ExecHandleResponse(WorkerExecHandleResponse {
                        job_id: req.job_id,
                        result: WorkerExecHandleResult::Subscribed,
                    });
                    if !write_worker_frame(&mut stream, corr, &ack) {
                        return;
                    }
                    let events = [
                        RuntimeExecStreamEvent::Chunk {
                            exec_id,
                            stream: RuntimeExecStreamKind::Stdout,
                            offset: 0,
                            data: b"hello\n".to_vec(),
                        },
                        RuntimeExecStreamEvent::Truncated {
                            exec_id,
                            stream: RuntimeExecStreamKind::Stderr,
                            dropped_until: 128,
                        },
                        RuntimeExecStreamEvent::Done {
                            exec_id,
                            state: RuntimeExecState::Exited {
                                exit_code: 0,
                                signal: None,
                            },
                        },
                    ];
                    for ev in events {
                        if !write_worker_frame(
                            &mut stream,
                            corr,
                            &WorkerMessage::ExecStreamEvent(ev),
                        ) {
                            return;
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

struct Stack {
    _dir: TempDir,
    api: ApiServer,
    log: SharedShardLog,
    worker: MockWorker,
}

impl Stack {
    fn start(tenants: Option<TenantRegistry>) -> Self {
        let dir = TempDir::new().expect("tempdir");
        let log = SharedShardLog::new(ShardLog::open(dir.path(), 0, LEADER).unwrap());
        let worker = MockWorker::start();
        log.register_worker(WorkerSummary {
            worker_id: 42,
            identity: "worker-42".into(),
            spiffe_uri: String::new(),
            listen_addr: worker.addr.to_string(),
            tunnel_addr: String::new(),
            arch: HostArch::X86_64,
            lease_term: LEASE,
            total_cpu_millis: 8000,
            free_cpu_millis: 8000,
            total_memory_mib: 8192,
            free_memory_mib: 8192,
            reclaimable: false,
            draining: false,
            active_jobs: 0,
        });
        let mut config = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        );
        if let Some(t) = tenants {
            config = config.with_tenants(t);
        }
        let api = ApiServer::start(config).expect("start api");
        Self {
            _dir: dir,
            api,
            log,
            worker,
        }
    }

    fn addr(&self) -> SocketAddr {
        self.api.local_addr()
    }

    fn create_ready_sandbox(&self, auth: Option<&str>) -> JobId {
        let mut headers = Vec::new();
        if let Some(a) = auth {
            headers.push(("Authorization", a));
        }
        let resp = http_request(self.addr(), "POST", "/v1/sandboxes", &headers, b"");
        assert_eq!(resp.status, 201, "create sandbox: {}", resp.body_text());
        let body = resp.body_text();
        let start = body.find(r#""job_id":""#).expect("job_id in body") + 10;
        let job_id: JobId = body[start..]
            .split_once('"')
            .expect("closing quote")
            .0
            .parse()
            .unwrap();
        self.log
            .append_placement(
                LEADER,
                PlacementRecord::assigned(job_id, 42, Attempt(1), EPOCH, 0, 0, 1_000),
            )
            .unwrap();
        self.log.report_ready(ReadyReport {
            job_id,
            attempt: Attempt(1),
            epoch: EPOCH,
            ready: true,
            control_endpoint: "local".into(),
            error_code: 0,
            error_message: String::new(),
        });
        job_id
    }
}

struct HttpResp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> HttpResp {
    let mut stream = TcpStream::connect(addr).expect("connect api");
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();

    let mut req = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n",
        body.len()
    );
    if !body.is_empty() {
        req.push_str("Content-Type: application/json\r\n");
    }
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    stream.write_all(req.as_bytes()).unwrap();
    if !body.is_empty() {
        stream.write_all(body).unwrap();
    }
    stream.flush().unwrap();

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).unwrap();
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("http header separator");
    let head = String::from_utf8(raw[..split].to_vec()).unwrap();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let parsed_headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let raw_body = &raw[split + 4..];
    let is_chunked = parsed_headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let decoded_body = if is_chunked {
        decode_chunked(raw_body)
    } else {
        raw_body.to_vec()
    };
    HttpResp {
        status,
        headers: parsed_headers,
        body: decoded_body,
    }
}

fn decode_chunked(mut input: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    loop {
        let crlf = input
            .windows(2)
            .position(|w| w == b"\r\n")
            .expect("chunk size CRLF");
        let size_str = std::str::from_utf8(&input[..crlf]).unwrap().trim();
        let size = usize::from_str_radix(size_str, 16).expect("hex chunk size");
        input = &input[crlf + 2..];
        if size == 0 {
            break;
        }
        out.extend_from_slice(&input[..size]);
        input = &input[size + 2..];
    }
    out
}

#[test]
fn exec_handle_lifecycle_stream_and_sync_exec_work_end_to_end() {
    let stack = Stack::start(None);
    let job_id = stack.create_ready_sandbox(None);

    // 1. POST /exec/start
    let start = http_request(
        stack.addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/exec/start"),
        &[],
        br#"{"command":["/bin/sh","-c","echo hello"],"detached":true,"stream":true}"#,
    );
    assert_eq!(start.status, 200, "{}", start.body_text());
    let start_body = start.body_text();
    assert!(start_body.contains(r#""exec_id":"101""#), "{start_body}");
    assert!(start_body.contains(r#""pid":9001"#), "{start_body}");
    assert!(start_body.contains(r#""state":"running""#), "{start_body}");

    // 2. GET /exec/101 (poll)
    let poll = http_request(
        stack.addr(),
        "GET",
        &format!("/v1/sandboxes/{job_id}/exec/101"),
        &[],
        b"",
    );
    assert_eq!(poll.status, 200, "{}", poll.body_text());
    let poll_body = poll.body_text();
    assert!(poll_body.contains(r#""exec_id":"101""#), "{poll_body}");
    assert!(poll_body.contains(r#""state":"running""#), "{poll_body}");
    assert!(poll_body.contains(r#""stdout_bytes":11"#), "{poll_body}");
    assert!(poll_body.contains(r#""stderr_bytes":4"#), "{poll_body}");

    // 2b. Unknown exec_id -> 404
    let missing = http_request(
        stack.addr(),
        "GET",
        &format!("/v1/sandboxes/{job_id}/exec/999"),
        &[],
        b"",
    );
    assert_eq!(missing.status, 404, "{}", missing.body_text());
    assert!(missing.body_text().contains(r#""error":"exec_not_found""#));

    // 3. GET /exec/101/output incremental offsets
    let out1 = http_request(
        stack.addr(),
        "GET",
        &format!(
            "/v1/sandboxes/{job_id}/exec/101/output?stdout_offset=0&stderr_offset=0&max_bytes=1024"
        ),
        &[],
        b"",
    );
    assert_eq!(out1.status, 200, "{}", out1.body_text());
    let out1_body = out1.body_text();
    assert!(out1_body.contains(r#""stdout":"hello ""#), "{out1_body}");
    assert!(
        out1_body.contains(r#""stdout_next_offset":6"#),
        "{out1_body}"
    );
    assert!(out1_body.contains(r#""stderr":"warn""#), "{out1_body}");
    assert!(
        out1_body.contains(r#""stderr_next_offset":4"#),
        "{out1_body}"
    );
    assert!(out1_body.contains(r#""done":false"#), "{out1_body}");

    let out2 = http_request(
        stack.addr(),
        "GET",
        &format!("/v1/sandboxes/{job_id}/exec/101/output?stdout_offset=6&stderr_offset=4"),
        &[],
        b"",
    );
    assert_eq!(out2.status, 200, "{}", out2.body_text());
    let out2_body = out2.body_text();
    assert!(out2_body.contains(r#""stdout":"world""#), "{out2_body}");
    assert!(
        out2_body.contains(r#""stdout_next_offset":11"#),
        "{out2_body}"
    );
    assert!(out2_body.contains(r#""done":true"#), "{out2_body}");

    // 4. POST /exec/101/kill
    let kill = http_request(
        stack.addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/exec/101/kill"),
        &[],
        br#"{"signal":15}"#,
    );
    assert_eq!(kill.status, 200, "{}", kill.body_text());
    let kill_body = kill.body_text();
    assert!(kill_body.contains(r#""exec_id":"101""#), "{kill_body}");
    assert!(kill_body.contains(r#""signaled":true"#), "{kill_body}");
    assert!(kill_body.contains(r#""signal":15"#), "{kill_body}");

    // 5. GET /exec/101/stream -> NDJSON chunk, truncated, done
    let stream = http_request(
        stack.addr(),
        "GET",
        &format!("/v1/sandboxes/{job_id}/exec/101/stream?stdout_offset=0&stderr_offset=0"),
        &[],
        b"",
    );
    assert_eq!(stream.status, 200, "{}", stream.body_text());
    assert_eq!(stream.header("content-type"), Some("application/x-ndjson"));
    let stream_text = stream.body_text();
    let stream_lines: Vec<&str> = stream_text.lines().filter(|l| !l.is_empty()).collect();
    assert_eq!(stream_lines.len(), 3, "stream body:\n{stream_text}");
    assert!(
        stream_lines[0].contains(r#""type":"chunk""#)
            && stream_lines[0].contains(r#""exec_id":"101""#)
            && stream_lines[0].contains(r#""stream":"stdout""#)
            && stream_lines[0].contains(r#""offset":0"#)
            && stream_lines[0].contains(r#""data":"hello\n""#),
        "line 0: {}",
        stream_lines[0]
    );
    assert!(
        stream_lines[1].contains(r#""type":"truncated""#)
            && stream_lines[1].contains(r#""stream":"stderr""#)
            && stream_lines[1].contains(r#""dropped_until":128"#),
        "line 1: {}",
        stream_lines[1]
    );
    assert!(
        stream_lines[2].contains(r#""type":"done""#)
            && stream_lines[2].contains(r#""state":"exited""#)
            && stream_lines[2].contains(r#""exit_code":0"#),
        "line 2: {}",
        stream_lines[2]
    );

    // 6. Existing synchronous POST /v1/sandboxes/<id>/exec still works untouched.
    let sync = http_request(
        stack.addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/exec"),
        &[],
        br#"{"command":["/bin/echo","ok"]}"#,
    );
    assert_eq!(sync.status, 200, "{}", sync.body_text());
    assert!(sync.body_text().contains(r#""stdout":"sync:/bin/echo ok""#));
}

#[test]
fn exec_handle_enforces_cross_tenant_isolation_and_validates_signals() {
    let tenants = TenantRegistry::new();
    tenants
        .create_tenant(TenantRecord::new(1, "t1", TenantQuotaMode::HomeShard))
        .unwrap();
    tenants
        .create_tenant(TenantRecord::new(2, "t2", TenantQuotaMode::HomeShard))
        .unwrap();
    let k1 = format!(
        "Bearer {}",
        tenants.issue_api_key(1, "k1").unwrap().plaintext_key
    );
    let k2 = format!(
        "Bearer {}",
        tenants.issue_api_key(2, "k2").unwrap().plaintext_key
    );

    let stack = Stack::start(Some(tenants));
    let job_id = stack.create_ready_sandbox(Some(&k1));

    // Tenant 2 gets 404 on every exec handle route for Tenant 1's sandbox.
    for (method, path, body) in [
        (
            "POST",
            format!("/v1/sandboxes/{job_id}/exec/start"),
            br#"{"command":["/bin/true"]}"#.as_slice(),
        ),
        (
            "GET",
            format!("/v1/sandboxes/{job_id}/exec/101"),
            b"".as_slice(),
        ),
        (
            "GET",
            format!("/v1/sandboxes/{job_id}/exec/101/output"),
            b"".as_slice(),
        ),
        (
            "POST",
            format!("/v1/sandboxes/{job_id}/exec/101/kill"),
            br#"{"signal":15}"#.as_slice(),
        ),
        (
            "GET",
            format!("/v1/sandboxes/{job_id}/exec/101/stream"),
            b"".as_slice(),
        ),
    ] {
        let resp = http_request(stack.addr(), method, &path, &[("Authorization", &k2)], body);
        assert_eq!(
            resp.status,
            404,
            "cross-tenant {method} {path}: {}",
            resp.body_text()
        );
    }

    // Invalid signals rejected with 400.
    for bad_body in [
        br#"{"signal":0}"#.as_slice(),
        br#"{"signal":65}"#.as_slice(),
    ] {
        let resp = http_request(
            stack.addr(),
            "POST",
            &format!("/v1/sandboxes/{job_id}/exec/101/kill"),
            &[("Authorization", &k1)],
            bad_body,
        );
        assert_eq!(resp.status, 400, "{}", resp.body_text());
        assert!(resp.body_text().contains(r#""error":"invalid_signal""#));
    }
}

#[test]
fn exec_handle_stream_disconnect_closes_worker_stream_on_quiet_exec() {
    let stack = Stack::start(None);
    let job_id = stack.create_ready_sandbox(None);

    let mut client = TcpStream::connect(stack.addr()).expect("connect api");
    client.set_read_timeout(Some(WAIT)).unwrap();
    client.set_write_timeout(Some(WAIT)).unwrap();
    let req = format!(
        "GET /v1/sandboxes/{job_id}/exec/202/stream HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n"
    );
    client.write_all(req.as_bytes()).unwrap();
    client.flush().unwrap();

    // Read response headers (`200 OK`, `application/x-ndjson`) and then close
    // the client socket while the mock worker emits zero events.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = client.read(&mut byte).expect("read stream head");
        assert!(n > 0, "unexpected EOF before headers");
        head.push(byte[0]);
    }
    let head_str = String::from_utf8(head).unwrap();
    assert!(head_str.starts_with("HTTP/1.1 200 OK"), "{head_str}");
    assert!(
        head_str
            .to_ascii_lowercase()
            .contains("application/x-ndjson"),
        "{head_str}"
    );

    drop(client);

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if stack.worker.quiet_disconnected.load(Ordering::Acquire) {
            return;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!(
        "API relay_stream did not close worker stream promptly after quiet HTTP client disconnect"
    );
}

#[test]
fn exec_handle_start_forwards_stdin_to_worker() {
    let stack = Stack::start(None);
    let job_id = stack.create_ready_sandbox(None);

    let resp = http_request(
        stack.addr(),
        "POST",
        &format!("/v1/sandboxes/{job_id}/exec/start"),
        &[],
        br#"{"command":["/bin/cat"],"stdin":"hello from api\n","detached":false,"stream":false}"#,
    );
    assert_eq!(resp.status, 200, "{}", resp.body_text());
    assert_eq!(
        *stack.worker.last_start_stdin.lock().unwrap(),
        Some(b"hello from api\n".to_vec())
    );
}
