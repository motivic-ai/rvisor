#![forbid(unsafe_code)]

//! `GET /v1/sandboxes/<id>/attach` and `/output` against a mock worker that speaks the
//! console messages on its `--listen` socket.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use rvisor_infra_api::{
    ApiBackend, ApiConfig, ApiServer, TenantQuotaMode, TenantRecord, TenantRegistry,
};
use rvisor_infra_log::rpc::WorkerSummary;
use rvisor_infra_log::{ReadyReport, ShardLog, SharedShardLog};
use rvisor_protocol::{
    Attempt, ConsoleAttachRequest, ConsoleAttachResponse, ConsoleReadRequest, ConsoleReadResponse,
    ConsoleStatus, ExitReason, ExitRecord, FrameHeader, HostArch, JobId, LeaderTerm, LeaseTerm,
    PlacementEpoch, PlacementRecord, RECORD_VERSION, TerminateResponse, TerminateStatus,
    WorkerMessage,
};

const LEADER: LeaderTerm = LeaderTerm(5);
const LEASE: LeaseTerm = LeaseTerm(11);
const EPOCH: PlacementEpoch = PlacementEpoch(2);
const WAIT: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Echo,
    Status(ConsoleStatus),
    CloseWithoutReply,
    SendThenEnd,
    ExecFail(i32),
    HangExec,
    GateExec,
}

#[derive(Default)]
struct ExecGateState {
    arrived: usize,
    released: usize,
}

#[derive(Default)]
struct ExecGate {
    state: Mutex<ExecGateState>,
    changed: Condvar,
}

#[derive(Default)]
struct Seen {
    attaches: Vec<ConsoleAttachRequest>,
    reads: Vec<ConsoleReadRequest>,
    terminates: usize,
}

struct MockWorker {
    addr: SocketAddr,
    mode: Arc<Mutex<Mode>>,
    seen: Arc<Mutex<Seen>>,
    exec_gate: Arc<ExecGate>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

fn read_frame(stream: &mut TcpStream) -> Option<(u64, WorkerMessage)> {
    let mut hdr = [0u8; FrameHeader::WIRE_LEN];
    stream.read_exact(&mut hdr).ok()?;
    let h = FrameHeader::decode(&hdr).ok()?;
    let mut full = hdr.to_vec();
    full.resize(FrameHeader::WIRE_LEN + h.payload_len as usize, 0);
    stream.read_exact(&mut full[FrameHeader::WIRE_LEN..]).ok()?;
    let (h, msg) = WorkerMessage::decode_frame(&full).ok()?;
    Some((h.correlation_id, msg))
}

fn serve_peer(
    mut stream: TcpStream,
    mode: Mode,
    seen: &Mutex<Seen>,
    exec_gate: &ExecGate,
    stop: &AtomicBool,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let deadline = Instant::now() + WAIT;
    let frame = loop {
        let mut probe = [0u8; 1];
        match stream.peek(&mut probe) {
            Ok(0) => return,
            Ok(_) => {
                let _ = stream.set_read_timeout(Some(WAIT));
                break read_frame(&mut stream);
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
    if mode == Mode::CloseWithoutReply {
        return;
    }
    let status = match mode {
        Mode::Status(s) => s,
        _ => ConsoleStatus::Ok,
    };
    let reply = match msg {
        WorkerMessage::ExecRequest(req) => {
            assert_ne!(req.request_id, [0; 16]);
            assert!(req.issued_unix_ms > 0);
            if mode == Mode::HangExec {
                let mut g = exec_gate.state.lock().unwrap();
                g.arrived += 1;
                exec_gate.changed.notify_all();
                while !stop.load(Ordering::Acquire) {
                    let (ng, _) = exec_gate
                        .changed
                        .wait_timeout(g, Duration::from_millis(50))
                        .unwrap();
                    g = ng;
                }
                return;
            }
            if mode == Mode::GateExec {
                let mut g = exec_gate.state.lock().unwrap();
                g.arrived += 1;
                let ticket = g.arrived;
                exec_gate.changed.notify_all();
                while !stop.load(Ordering::Acquire) && g.released < ticket {
                    let (ng, _) = exec_gate
                        .changed
                        .wait_timeout(g, Duration::from_millis(50))
                        .unwrap();
                    g = ng;
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
            }
            if let Mode::ExecFail(code) = mode {
                WorkerMessage::ExecResponse(rvisor_protocol::WorkerExecResponse {
                    job_id: req.job_id,
                    result: rvisor_protocol::RuntimeExecResult::Failed {
                        code,
                        message: format!("mock fail {code}"),
                    },
                })
            } else {
                WorkerMessage::ExecResponse(rvisor_protocol::WorkerExecResponse {
                    job_id: req.job_id,
                    result: rvisor_protocol::RuntimeExecResult::Exited {
                        exit_code: 7,
                        stdout: format!("{}:{}", req.exec.argv.join(" "), req.exec.timeout_ms)
                            .into_bytes(),
                        stderr: b"stderr\n".to_vec(),
                    },
                })
            }
        }
        WorkerMessage::ConsoleAttachRequest(req) => {
            seen.lock().unwrap().attaches.push(req);
            WorkerMessage::ConsoleAttachResponse(ConsoleAttachResponse {
                job_id: req.job_id,
                status,
            })
        }
        WorkerMessage::ConsoleReadRequest(req) => {
            seen.lock().unwrap().reads.push(req);
            WorkerMessage::ConsoleReadResponse(ConsoleReadResponse {
                job_id: req.job_id,
                status,
                offset: req.offset + 3,
                data: if status == ConsoleStatus::Ok {
                    b"\x00out\xff".to_vec()
                } else {
                    Vec::new()
                },
            })
        }
        WorkerMessage::TerminateRequest(req) => {
            seen.lock().unwrap().terminates += 1;
            WorkerMessage::TerminateResponse(TerminateResponse {
                job_id: req.job_id,
                status: TerminateStatus::Delivered,
            })
        }
        _ => return,
    };
    let is_attach = matches!(reply, WorkerMessage::ConsoleAttachResponse(_));
    if stream
        .write_all(
            &reply
                .encode_frame_with_version(rvisor_protocol::PROTOCOL_VERSION, corr)
                .unwrap(),
        )
        .is_err()
        || !is_attach
        || status != ConsoleStatus::Ok
    {
        return;
    }
    if mode == Mode::SendThenEnd {
        let _ = stream.write_all(b"tail-bytes");
        let _ = stream.shutdown(Shutdown::Write);
        let mut sink = [0u8; 64];
        let _ = stream.set_read_timeout(Some(WAIT));
        while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
        return;
    }
    let _ = stream.set_read_timeout(Some(Duration::from_millis(100)));
    let mut buf = [0u8; 4096];
    while !stop.load(Ordering::Acquire) {
        match stream.read(&mut buf) {
            Ok(0) => return,
            Ok(n) => {
                if stream.write_all(&buf[..n]).is_err() {
                    return;
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
            Err(_) => return,
        }
    }
}

impl MockWorker {
    fn start(mode: Mode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let mode = Arc::new(Mutex::new(mode));
        let seen = Arc::new(Mutex::new(Seen::default()));
        let exec_gate = Arc::new(ExecGate::default());
        let stop = Arc::new(AtomicBool::new(false));
        let (mode_c, seen_c, gate_c, stop_c) = (
            Arc::clone(&mode),
            Arc::clone(&seen),
            Arc::clone(&exec_gate),
            Arc::clone(&stop),
        );
        let handle = thread::spawn(move || {
            let mut peers = Vec::new();
            while !stop_c.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let mode = *mode_c.lock().unwrap();
                        let (seen, gate, stop) = (
                            Arc::clone(&seen_c),
                            Arc::clone(&gate_c),
                            Arc::clone(&stop_c),
                        );
                        peers.push(thread::spawn(move || {
                            serve_peer(stream, mode, &seen, &gate, &stop)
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
            mode,
            seen,
            exec_gate,
            stop,
            handle: Some(handle),
        }
    }

    fn wait_exec_arrived(&self, count: usize, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut g = self.exec_gate.state.lock().unwrap();
        while g.arrived < count {
            let rem = deadline.saturating_duration_since(Instant::now());
            assert!(
                !rem.is_zero(),
                "timed out waiting for {count} execs (saw {})",
                g.arrived
            );
            let (ng, _) = self.exec_gate.changed.wait_timeout(g, rem).unwrap();
            g = ng;
        }
    }

    fn release_execs(&self, count: usize) {
        let mut g = self.exec_gate.state.lock().unwrap();
        g.released += count;
        self.exec_gate.changed.notify_all();
    }

    fn set_mode(&self, mode: Mode) {
        *self.mode.lock().unwrap() = mode;
    }

    fn terminates(&self) -> usize {
        self.seen.lock().unwrap().terminates
    }
}

impl Drop for MockWorker {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.exec_gate.changed.notify_all();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Stack {
    api: ApiServer,
    log: SharedShardLog,
    worker: MockWorker,
}

impl Stack {
    fn start(mode: Mode, tenants: Option<TenantRegistry>) -> Self {
        Self::start_with(mode, |config| match tenants {
            Some(t) => config.with_tenants(t),
            None => config,
        })
    }

    fn start_with(mode: Mode, configure: impl FnOnce(ApiConfig) -> ApiConfig) -> Self {
        let log = SharedShardLog::new(ShardLog::in_memory(0, LEADER));
        let worker = MockWorker::start(mode);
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
        let config = ApiConfig::new(
            "127.0.0.1:0".parse().unwrap(),
            ApiBackend::EmbeddedLog(log.clone()),
        )
        .with_terminate_wait_timeout(Duration::from_millis(300));
        let api = ApiServer::start(configure(config)).unwrap();
        Self { api, log, worker }
    }

    fn addr(&self) -> SocketAddr {
        self.api.local_addr()
    }

    fn create_placed(&self, auth: Option<&str>) -> JobId {
        let headers: Vec<(&str, &str)> = auth.map(|a| ("Authorization", a)).into_iter().collect();
        let c = http(self.addr(), "POST", "/v1/sandboxes", &headers);
        assert_eq!(c.status, 201, "{}", c.body_text());
        let body = c.body_text();
        let start = body.find(r#""job_id":""#).expect("job_id in JSON body") + 10;
        let job_id: JobId = body[start..]
            .split_once('"')
            .expect("closing quote for job_id")
            .0
            .parse()
            .unwrap();
        self.log
            .append_placement(
                LEADER,
                PlacementRecord::assigned(job_id, 42, Attempt(1), EPOCH, 0, 0, 1_000),
            )
            .unwrap();
        job_id
    }
}

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Resp {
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

fn read_head(stream: &mut TcpStream) -> (u16, Vec<(String, String)>) {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut b).expect("read head");
        assert_eq!(
            n,
            1,
            "EOF in response head: {:?}",
            String::from_utf8_lossy(&head)
        );
        head.push(b[0]);
    }
    let text = String::from_utf8(head).unwrap();
    let mut lines = text.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    (status, headers)
}

fn connect(addr: SocketAddr) -> TcpStream {
    let s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(WAIT)).unwrap();
    s.set_write_timeout(Some(WAIT)).unwrap();
    s
}

fn http(addr: SocketAddr, method: &str, path: &str, headers: &[(&str, &str)]) -> Resp {
    let mut s = connect(addr);
    let mut req = format!("{method} {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    for (k, v) in headers {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("Content-Length: 0\r\n\r\n");
    s.write_all(req.as_bytes()).unwrap();
    let (status, headers) = read_head(&mut s);
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).unwrap();
    Resp {
        status,
        headers,
        body,
    }
}

fn get(addr: SocketAddr, path: &str, headers: &[(&str, &str)]) -> Resp {
    http(addr, "GET", path, headers)
}

/// Send an attach request with `early` right behind its head.
fn attach(
    addr: SocketAddr,
    query: &str,
    auth: Option<&str>,
    early: &[u8],
) -> (TcpStream, u16, Vec<(String, String)>) {
    let mut s = connect(addr);
    let mut req = format!(
        "GET /v1/sandboxes/job-0000000000000001/attach{query} HTTP/1.1\r\nHost: test\r\n\
         Connection: Upgrade\r\nUpgrade: rvisor-console/1\r\n"
    )
    .into_bytes();
    if let Some(a) = auth {
        req.extend_from_slice(format!("Authorization: {a}\r\n").as_bytes());
    }
    req.extend_from_slice(b"\r\n");
    req.extend_from_slice(early);
    s.write_all(&req).unwrap();
    let (status, headers) = read_head(&mut s);
    if status == 101 {
        let upgrade = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("upgrade"));
        assert_eq!(upgrade.map(|(_, v)| v.as_str()), Some("rvisor-console/1"));
    }
    (s, status, headers)
}

fn read_body(s: &mut TcpStream, headers: &[(String, String)]) -> String {
    let len: usize = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .map_or(0, |(_, v)| v.parse().unwrap());
    let mut body = vec![0u8; len];
    s.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
}

fn wait_until(what: &str, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + WAIT;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn create_rejects_stream_shell_and_attach_upgrades_separately() {
    let stack = Stack::start(Mode::Echo, None);

    // `stream_shell` is removed on POST /v1/sandboxes (both with and without Upgrade headers).
    let rejected_plain = http(stack.addr(), "POST", "/v1/sandboxes?stream_shell=1", &[]);
    assert_eq!(rejected_plain.status, 400, "{}", rejected_plain.body_text());
    assert!(
        rejected_plain.body_text().contains("stream_shell"),
        "{}",
        rejected_plain.body_text()
    );

    let rejected_upgrade = http(
        stack.addr(),
        "POST",
        "/v1/sandboxes?stream_shell=1&offset=42",
        &[("Connection", "Upgrade"), ("Upgrade", "rvisor-console/1")],
    );
    assert_eq!(
        rejected_upgrade.status,
        400,
        "{}",
        rejected_upgrade.body_text()
    );
    assert!(
        rejected_upgrade.body_text().contains("stream_shell"),
        "{}",
        rejected_upgrade.body_text()
    );

    // Canonical flow: cold create via POST /v1/sandboxes, then attach via GET /v1/sandboxes/<id>/attach.
    let id = stack.create_placed(None);
    assert_eq!(id, JobId::new(0, 1));
    stack.log.report_ready(ReadyReport {
        job_id: id,
        attempt: Attempt(1),
        epoch: EPOCH,
        ready: true,
        control_endpoint: "local".into(),
        error_code: 0,
        error_message: String::new(),
    });

    let (mut s, status, _) = attach(stack.addr(), "?offset=42", None, b"early");
    assert_eq!(status, 101);
    let mut buf = [0; 5];
    s.read_exact(&mut buf).unwrap();
    assert_eq!(&buf, b"early");
    drop(s);
    assert_eq!(stack.worker.seen.lock().unwrap().attaches[0].offset, 42);
}

#[test]
fn attach_upgrades_and_relays_bytes_unchanged_both_ways() {
    let stack = Stack::start(Mode::Echo, None);
    let job_id = stack.create_placed(None);
    assert_eq!(job_id, JobId::new(0, 1));

    let early: &[u8] = b"\x01\x03\x00\x00\x00abc";
    let (mut s, status, _) = attach(stack.addr(), "?offset=77", None, early);
    assert_eq!(status, 101);
    let mut back = vec![0u8; early.len()];
    s.read_exact(&mut back).unwrap();
    assert_eq!(back, early);

    let bulk: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let mut writer = s.try_clone().unwrap();
    let sent = bulk.clone();
    let w = thread::spawn(move || writer.write_all(&sent).unwrap());
    let mut echoed = vec![0u8; bulk.len()];
    s.read_exact(&mut echoed).unwrap();
    w.join().unwrap();
    assert_eq!(echoed, bulk);

    let seen = stack.worker.seen.lock().unwrap().attaches.clone();
    assert_eq!(
        seen,
        [ConsoleAttachRequest {
            leader_term: LEADER,
            lease_term: LEASE,
            job_id,
            epoch: EPOCH,
            offset: 77,
            auth: [0; 32],
        }]
    );
}

#[test]
fn attach_without_upgrade_headers_is_rejected() {
    let stack = Stack::start(Mode::Echo, None);
    stack.create_placed(None);
    let r = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/attach",
        &[],
    );
    assert_eq!(r.status, 400);
    assert_eq!(r.header("upgrade"), Some("rvisor-console/1"));
    assert!(
        r.body_text().contains("upgrade_required"),
        "{}",
        r.body_text()
    );
    let r = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/attach",
        &[("Upgrade", "websocket"), ("Connection", "Upgrade")],
    );
    assert_eq!(r.status, 400);
    let post = http(
        stack.addr(),
        "POST",
        "/v1/sandboxes/job-0000000000000001/logs",
        &[],
    );
    assert_eq!(post.status, 405);
    // Removed /output alias returns 404.
    let legacy_output = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/output",
        &[],
    );
    assert_eq!(legacy_output.status, 404);
    assert!(stack.worker.seen.lock().unwrap().attaches.is_empty());
}

#[test]
fn output_returns_bytes_and_offsets() {
    let stack = Stack::start(Mode::Echo, None);
    stack.create_placed(None);
    let r = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/logs?offset=10",
        &[],
    );
    assert_eq!(r.status, 200, "{}", r.body_text());
    assert_eq!(r.header("content-type"), Some("application/octet-stream"));
    assert_eq!(r.body, b"\x00out\xff");
    assert_eq!(r.header("x-rvisor-output-offset"), Some("13"));
    assert_eq!(r.header("x-rvisor-output-next"), Some("18"));
    let read = stack.worker.seen.lock().unwrap().reads[0];
    assert_eq!(
        (
            read.leader_term,
            read.lease_term,
            read.epoch,
            read.offset,
            read.max_len
        ),
        (LEADER, LEASE, EPOCH, 10, 1 << 20)
    );
    let bad = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/logs?offset=-1",
        &[],
    );
    assert_eq!(bad.status, 400);
}

#[test]
fn worker_answers_map_to_http_statuses() {
    let stack = Stack::start(Mode::Echo, None);
    stack.create_placed(None);
    let cases = [
        (Mode::Status(ConsoleStatus::NoConsole), 409, "no_console"),
        (
            Mode::Status(ConsoleStatus::NotFound),
            409,
            "worker_job_not_found",
        ),
        (Mode::Status(ConsoleStatus::Busy), 503, "console_busy"),
        (Mode::CloseWithoutReply, 501, "not_implemented"),
    ];
    for (mode, status, code) in cases {
        stack.worker.set_mode(mode);
        let out = get(stack.addr(), "/v1/sandboxes/job-0000000000000001/logs", &[]);
        assert_eq!(out.status, status, "{}", out.body_text());
        assert!(out.body_text().contains(code), "{}", out.body_text());
        let (mut s, got, headers) = attach(stack.addr(), "", None, b"");
        assert_eq!(got, status);
        assert!(read_body(&mut s, &headers).contains(code));
    }

    let unplaced = http(stack.addr(), "POST", "/v1/sandboxes", &[]);
    assert_eq!(unplaced.status, 201);
    let r = get(stack.addr(), "/v1/sandboxes/job-0000000000000002/logs", &[]);
    assert_eq!(r.status, 409);
    assert!(r.body_text().contains("job_not_placed"));
}

#[test]
fn another_tenant_gets_the_unknown_id_404_on_both_routes() {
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
    let stack = Stack::start(Mode::Echo, Some(tenants));
    let job_id = stack.create_placed(Some(&k1));
    assert_eq!(job_id, JobId::new(0, 1));

    let own = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/logs",
        &[("Authorization", &k1)],
    );
    assert_eq!(own.status, 200);
    let reads_before = stack.worker.seen.lock().unwrap().reads.len();

    for route in ["logs", "attach"] {
        let headers = [
            ("Authorization", k2.as_str()),
            ("Connection", "Upgrade"),
            ("Upgrade", "rvisor-console/1"),
        ];
        let other = get(
            stack.addr(),
            &format!("/v1/sandboxes/job-0000000000000001/{route}"),
            &headers,
        );
        let unknown = get(
            stack.addr(),
            &format!("/v1/sandboxes/job-0000000000000009/{route}"),
            &headers,
        );
        assert_eq!(other.status, 404);
        assert_eq!(unknown.status, 404);
        assert_eq!(
            other
                .body_text()
                .replace("job-0000000000000001", "job-0000000000000009"),
            unknown.body_text()
        );
        let unauth = get(
            stack.addr(),
            &format!("/v1/sandboxes/job-0000000000000001/{route}"),
            &headers[1..],
        );
        assert_eq!(unauth.status, 401);
    }
    let seen = stack.worker.seen.lock().unwrap();
    assert_eq!(seen.reads.len(), reads_before);
    assert!(seen.attaches.is_empty());
}

#[test]
fn kill_on_close_terminates_when_the_client_goes_away() {
    let stack = Stack::start(Mode::Echo, None);
    stack.create_placed(None);

    let (s, status, _) = attach(stack.addr(), "?kill_on_close=0", None, b"");
    assert_eq!(status, 101);
    drop(s);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(stack.worker.terminates(), 0);

    let (s, status, _) = attach(stack.addr(), "?kill_on_close=1", None, b"");
    assert_eq!(status, 101);
    drop(s);
    wait_until("TerminateRequest", || stack.worker.terminates() == 1);

    let bad = attach(stack.addr(), "?kill_on_close=yes", None, b"").1;
    assert_eq!(bad, 400);
}

#[test]
fn kill_on_close_does_not_terminate_a_job_that_moved() {
    let stack = Stack::start(Mode::Echo, None);
    let moved_worker = MockWorker::start(Mode::Echo);
    stack.log.register_worker(WorkerSummary {
        worker_id: 43,
        identity: "worker-43".into(),
        spiffe_uri: String::new(),
        listen_addr: moved_worker.addr.to_string(),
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
    let job_id = stack.create_placed(None);

    // Attach against the initial placement (worker 42, EPOCH).
    let (s, status, _) = attach(stack.addr(), "?kill_on_close=1", None, b"");
    assert_eq!(status, 101);

    // Move the job to worker 43 at epoch + 1 before the attach stream closes.
    stack
        .log
        .append_placement(
            LEADER,
            PlacementRecord::assigned(
                job_id,
                43,
                Attempt(1),
                PlacementEpoch(EPOCH.0 + 1),
                0,
                0,
                1_000,
            ),
        )
        .unwrap();

    // Closing the old attach stream must not terminate the moved job at either worker.
    drop(s);
    thread::sleep(Duration::from_millis(600));
    assert_eq!(stack.worker.terminates(), 0);
    assert_eq!(moved_worker.terminates(), 0);
}

#[test]
fn attaches_are_capped_below_the_connection_limit() {
    let stack = Stack::start_with(Mode::Echo, |c| c.with_max_connections(4));
    stack.create_placed(None);
    let first = attach(stack.addr(), "", None, b"");
    let second = attach(stack.addr(), "", None, b"");
    assert_eq!((first.1, second.1), (101, 101));
    let (mut s, status, headers) = attach(stack.addr(), "", None, b"");
    assert_eq!(status, 503);
    assert!(read_body(&mut s, &headers).contains("too_many_attaches"));
    drop(first);
    wait_until("a free attach slot", || {
        attach(stack.addr(), "", None, b"").1 == 101
    });
    assert_eq!(get(stack.addr(), "/healthz", &[]).status, 200);
}

#[test]
fn worker_end_of_stream_reaches_the_client_after_the_last_byte() {
    let stack = Stack::start(Mode::SendThenEnd, None);
    stack.create_placed(None);
    let (mut s, status, _) = attach(stack.addr(), "", None, b"");
    assert_eq!(status, 101);
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"tail-bytes");
}

#[test]
fn shutdown_with_an_idle_attach_is_prompt() {
    let mut stack = Stack::start(Mode::Echo, None);
    stack.create_placed(None);
    let (mut s, status, _) = attach(stack.addr(), "", None, b"");
    assert_eq!(status, 101);
    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    stack.api.shutdown();
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "shutdown took {:?}",
        started.elapsed()
    );
    let mut rest = Vec::new();
    let _ = s.read_to_end(&mut rest);
    assert!(rest.is_empty());
}

#[test]
fn output_and_attach_work_after_job_exits() {
    let stack = Stack::start(Mode::SendThenEnd, None);
    let job_id = stack.create_placed(None);
    assert_eq!(job_id, JobId::new(0, 1));

    stack
        .log
        .append_exit(
            LEADER,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 42,
                epoch: EPOCH,
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    let status = stack.log.query_job(job_id);
    assert!(status.placement.is_none());
    assert!(status.exit.is_some());

    let out = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/logs?offset=10",
        &[],
    );
    assert_eq!(out.status, 200, "{}", out.body_text());
    assert_eq!(out.header("content-type"), Some("application/octet-stream"));
    assert_eq!(out.body, b"\x00out\xff");
    assert_eq!(out.header("x-rvisor-output-offset"), Some("13"));
    assert_eq!(out.header("x-rvisor-output-next"), Some("18"));
    let read = stack.worker.seen.lock().unwrap().reads[0];
    assert_eq!(
        (read.leader_term, read.lease_term, read.epoch, read.offset),
        (LEADER, LEASE, EPOCH, 10)
    );

    let (mut s, status, _) = attach(stack.addr(), "?kill_on_close=1", None, b"");
    assert_eq!(status, 101);
    let mut rest = Vec::new();
    s.read_to_end(&mut rest).unwrap();
    assert_eq!(rest, b"tail-bytes");
    drop(s);
    thread::sleep(Duration::from_millis(200));
    assert_eq!(stack.worker.terminates(), 0);
}

#[test]
fn output_returns_retained_bytes_when_job_exits_during_placement_wait() {
    let stack = Stack::start(Mode::Echo, None);
    let created = http(stack.addr(), "POST", "/v1/sandboxes", &[]);
    assert_eq!(created.status, 201, "{}", created.body_text());
    let job_id = JobId::new(0, 1);

    let log = stack.log.clone();
    let placer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(50));
        log.append_placement(
            LEADER,
            PlacementRecord::assigned(job_id, 42, Attempt(1), EPOCH, 0, 0, 1_000),
        )
        .unwrap();
        log.append_exit(
            LEADER,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Exited,
                worker_id: 42,
                epoch: EPOCH,
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();
    });

    let out = get(
        stack.addr(),
        "/v1/sandboxes/job-0000000000000001/logs?offset=4",
        &[],
    );
    placer.join().unwrap();
    assert_eq!(out.status, 200, "{}", out.body_text());
    assert_eq!(out.body, b"\x00out\xff");
    assert_eq!(out.header("x-rvisor-output-offset"), Some("7"));
    assert_eq!(out.header("x-rvisor-output-next"), Some("12"));
}

#[test]
fn pre_placement_exit_returns_job_not_placed() {
    let stack = Stack::start(Mode::Echo, None);
    let created = http(stack.addr(), "POST", "/v1/sandboxes", &[]);
    assert_eq!(created.status, 201, "{}", created.body_text());
    let job_id = JobId::new(0, 1);

    stack
        .log
        .append_placement(
            LEADER,
            PlacementRecord::assigned(job_id, 0, Attempt(1), EPOCH, 0, 0, 1_000),
        )
        .unwrap();
    stack
        .log
        .append_exit(
            LEADER,
            ExitRecord {
                record_version: RECORD_VERSION,
                job_id,
                reason: ExitReason::Killed,
                worker_id: 0,
                epoch: EPOCH,
                attempt: Attempt(1),
                exit_code: 0,
                exited_at_unix_ms: 1,
                cpu_usec_total: 0,
                mem_byte_ms_total: 0,
            },
        )
        .unwrap();

    let out = get(stack.addr(), "/v1/sandboxes/job-0000000000000001/logs", &[]);
    assert_eq!(out.status, 409, "{}", out.body_text());
    assert!(
        out.body_text().contains("job_not_placed"),
        "{}",
        out.body_text()
    );

    let (mut s, status, headers) = attach(stack.addr(), "", None, b"");
    assert_eq!(status, 409);
    let body = read_body(&mut s, &headers);
    assert!(body.contains("job_not_placed"), "{body}");

    let seen = stack.worker.seen.lock().unwrap();
    assert!(seen.reads.is_empty());
    assert!(seen.attaches.is_empty());
}

#[test]
fn exec_returns_the_status_and_separate_output_from_the_placed_worker() {
    let stack = Stack::start(Mode::Echo, None);
    let id = stack.create_placed(None);
    let log = stack.log.clone();
    let ready = thread::spawn(move || {
        thread::sleep(Duration::from_millis(30));
        log.report_ready(rvisor_infra_log::ReadyReport {
            job_id: id,
            attempt: Attempt(1),
            epoch: EPOCH,
            ready: true,
            control_endpoint: "local".into(),
            error_code: 0,
            error_message: String::new(),
        });
    });
    let mut stream = connect(stack.addr());
    let body = r#"{"command":["/bin/echo","two words"],"env":{"FLAG":"x=y"},"workdir":"/tmp","timeout_ms":100}"#;
    write!(stream,"POST /v1/sandboxes/job-0000000000000001/exec HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
    let (status, headers) = read_head(&mut stream);
    let result = read_body(&mut stream, &headers);
    ready.join().unwrap();
    assert_eq!(status, 200, "{result}");
    assert!(
        result.contains(r#""stdout":"/bin/echo two words:100""#),
        "{result}"
    );
    assert!(result.contains(r#""stderr":"stderr\n""#));
    assert!(result.contains(r#""exit_code":7"#));
    assert!(result.contains(r#""timeout_ms":100"#), "{result}");
}

#[test]
fn exec_defaults_timeout_maps_worker_errors_and_unblocks_on_shutdown() {
    use rvisor_protocol::DEFAULT_EXEC_TIMEOUT_MS;

    let stack = Stack::start(Mode::Echo, None);
    let id = stack.create_placed(None);
    stack.log.report_ready(ReadyReport {
        job_id: id,
        attempt: Attempt(1),
        epoch: EPOCH,
        ready: true,
        control_endpoint: "local".into(),
        error_code: 0,
        error_message: String::new(),
    });

    let post_exec = |addr: SocketAddr, body: &str| {
        let mut stream = connect(addr);
        write!(
            stream,
            "POST /v1/sandboxes/job-0000000000000001/exec HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let (status, headers) = read_head(&mut stream);
        let text = read_body(&mut stream, &headers);
        (status, text)
    };

    // Omitted and null timeout_ms both resolve to DEFAULT_EXEC_TIMEOUT_MS and return it.
    for body in [
        r#"{"command":["/bin/true"]}"#,
        r#"{"command":["/bin/true"],"timeout_ms":null}"#,
    ] {
        let (status, text) = post_exec(stack.addr(), body);
        assert_eq!(status, 200, "{text}");
        assert!(
            text.contains(&format!(r#""timeout_ms":{DEFAULT_EXEC_TIMEOUT_MS}"#)),
            "{text}"
        );
        assert!(
            text.contains(&format!("/bin/true:{DEFAULT_EXEC_TIMEOUT_MS}")),
            "{text}"
        );
    }

    // Worker -3 -> 409 worker_job_not_found; -74 -> 409 exec_request_refused; -95 -> 501; -110 -> 408.
    *stack.worker.mode.lock().unwrap() = Mode::ExecFail(-3);
    let (status, text) = post_exec(stack.addr(), r#"{"command":["/bin/true"]}"#);
    assert_eq!(status, 409, "{text}");
    assert!(text.contains(r#""error":"worker_job_not_found""#), "{text}");

    *stack.worker.mode.lock().unwrap() = Mode::ExecFail(-74);
    let (status, text) = post_exec(stack.addr(), r#"{"command":["/bin/true"]}"#);
    assert_eq!(status, 409, "{text}");
    assert!(text.contains(r#""error":"exec_request_refused""#), "{text}");

    *stack.worker.mode.lock().unwrap() = Mode::ExecFail(-95);
    let (status, text) = post_exec(stack.addr(), r#"{"command":["/bin/true"]}"#);
    assert_eq!(status, 501, "{text}");
    assert!(text.contains(r#""error":"not_implemented""#), "{text}");

    *stack.worker.mode.lock().unwrap() = Mode::ExecFail(-110);
    let (status, text) = post_exec(
        stack.addr(),
        r#"{"command":["/bin/true"],"timeout_ms":450}"#,
    );
    assert_eq!(status, 408, "{text}");
    assert!(text.contains(r#""error":"exec_timeout""#), "{text}");
    assert!(text.contains(r#""timeout_ms":450"#), "{text}");

    // Server shutdown must not wait for a long exec timeout.
    *stack.worker.mode.lock().unwrap() = Mode::HangExec;
    let addr = stack.addr();
    let req_thread = thread::spawn(move || {
        post_exec(
            addr,
            r#"{"command":["/bin/sleep","60"],"timeout_ms":60000}"#,
        )
    });
    stack.worker.wait_exec_arrived(1, WAIT);
    let drop_start = Instant::now();
    drop(stack);
    assert!(
        drop_start.elapsed() < Duration::from_secs(3),
        "shutdown stalled on in-flight exec for {:?}",
        drop_start.elapsed()
    );
    let _ = req_thread.join();
}

#[test]
fn exec_slot_cap_returns_503_with_retry_after_keeps_healthz_200_and_releases_on_finish() {
    let stack = Stack::start_with(Mode::GateExec, |c| c.with_max_connections(4));
    let id = stack.create_placed(None);
    stack.log.report_ready(ReadyReport {
        job_id: id,
        attempt: Attempt(1),
        epoch: EPOCH,
        ready: true,
        control_endpoint: "local".into(),
        error_code: 0,
        error_message: String::new(),
    });

    let post_exec = |addr: SocketAddr, body: &str| {
        let mut stream = connect(addr);
        write!(
            stream,
            "POST /v1/sandboxes/job-0000000000000001/exec HTTP/1.1\r\nHost: test\r\nConnection: close\r\nContent-Type: application/json\r\nAccept: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let (status, headers) = read_head(&mut stream);
        let text = read_body(&mut stream, &headers);
        (status, headers, text)
    };

    let (tx, rx) = mpsc::channel();
    let mut blocked = Vec::new();
    for _ in 0..2 {
        let addr = stack.addr();
        let tx = tx.clone();
        blocked.push(thread::spawn(move || {
            let (status, _, text) = post_exec(addr, r#"{"command":["/bin/true"]}"#);
            let _ = tx.send((status, text));
        }));
    }
    stack.worker.wait_exec_arrived(2, WAIT);

    let (status, headers, text) = post_exec(stack.addr(), r#"{"command":["/bin/true"]}"#);
    assert_eq!(status, 503, "{text}");
    assert!(text.contains(r#""error":"exec_busy""#), "{text}");
    assert!(
        headers
            .iter()
            .any(|(k, v)| k.eq_ignore_ascii_case("retry-after") && !v.is_empty()),
        "missing Retry-After header: {headers:?}"
    );

    let health = http(stack.addr(), "GET", "/healthz", &[]);
    assert_eq!(health.status, 200, "{}", health.body_text());

    stack.worker.release_execs(1);
    let (done_status, done_text) = rx.recv_timeout(WAIT).expect("one blocked exec finishes");
    assert_eq!(done_status, 200, "{done_text}");

    stack.worker.set_mode(Mode::Echo);
    let (status, _, text) = post_exec(stack.addr(), r#"{"command":["/bin/true"]}"#);
    assert_eq!(status, 200, "{text}");

    stack.worker.release_execs(1);
    let (done_status, done_text) = rx.recv_timeout(WAIT).expect("second blocked exec finishes");
    assert_eq!(done_status, 200, "{done_text}");
    for h in blocked {
        h.join().unwrap();
    }
}
